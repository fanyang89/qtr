(ns qtr.jepsen.nemesis
  "Jepsen nemesis for explicit qtr lifecycle and guest network faults."
  (:require [jepsen.nemesis :as nemesis]
            [qtr.jepsen.api :as api]
            [qtr.jepsen.cluster :as cluster]
            [qtr.jepsen.partition :as partition]))

(def ^:private faults #{:partition :heal :netem :disconnect :block-fault :power-loss :observe})
(def ^:private supported-actions (into faults #{:reset :reboot :suspend :resume}))
(def ^:private max-diagnostic-chars 512)

(defn- bounded [value]
  (let [value (str value)]
    (if (<= (count value) max-diagnostic-chars)
      value
      (str (subs value 0 max-diagnostic-chars) "..."))))

(defn- requested-targets [value]
  (cond
    (or (string? value) (keyword? value)) [value]
    (sequential? value) (vec value)
    (set? value) (vec (sort-by str value))
    :else (throw (ex-info "qtr nemesis :value must explicitly name a node or collection"
                          {:type ::invalid-target}))))

(defn- resolve-targets [qtr-cluster value]
  (let [nodes (cluster/node-map qtr-cluster)
        by-address (into {} (map (juxt :address identity) (vals nodes)))
        requested (requested-targets value)]
    (when-not (and (seq requested) (every? #(or (string? %) (keyword? %)) requested))
      (throw (ex-info "qtr nemesis requires nonempty targets containing only node names or addresses"
                      {:type ::invalid-target})))
    (loop [remaining requested
           seen #{}
           resolved []]
      (if-let [target (first remaining)]
        (let [logical (if (keyword? target) (name target) (str target))
              node (or (get nodes logical) (get by-address logical))]
          (when-not node
            (throw (ex-info (str "unknown qtr nemesis target " logical)
                            {:type ::invalid-target :target logical})))
          (if (contains? seen (:logical-node node))
            (recur (rest remaining) seen resolved)
            (recur (rest remaining)
                   (conj seen (:logical-node node))
                   (conj resolved node))))
        resolved))))

(defn- fault-path [cluster]
  ["runs" (:run-id cluster) "faults"])

(defn- absent? [cluster id]
  (let [records (api/get! (:api cluster) (fault-path cluster))]
    (and (sequential? records) (not-any? #(= id (:id %)) records))))

(defn- heal-native! [cluster pending]
  (reduce (fn [errors id]
            (try
              (try
                (let [result (api/post! (:api cluster) (into (fault-path cluster) [id "heal"]) nil)]
                  (when-not (= "healed" (:state result))
                    (throw (ex-info "fault still pending" {}))))
                (catch Throwable e
                  ;; A missing run or an unavailable endpoint is not confirmation.
                  (when-not (and (api/http-error? e 404) (absent? cluster id))
                    (throw e))))
              (swap! pending dissoc id)
              errors
              (catch Throwable e
                (conj errors {:fault-id id :message (bounded (.getMessage e))}))))
          [] (keys @pending)))

(defn- native-request [cluster action {:keys [from to direction node] :as opts}]
  (if (= :partition action)
    (let [sources (resolve-targets cluster from)
          targets (resolve-targets cluster to)
          edges (for [a sources b targets] [(:logical-node a) (:logical-node b)])]
      (when-not (and (#{:one-way :both} direction)
                     (apply distinct? (map :vm-id (concat sources targets))))
        (throw (ex-info "expected disjoint partition and :both or :one-way" {})))
      [(assoc opts :kind "networkPartition" :from (mapv :vm-id sources)
              :to (mapv :vm-id targets) :direction (if (= direction :both) "both" "oneWay"))
       (cond-> (vec edges) (= direction :both) (into (map (comp vec reverse) edges)))])
    (let [nodes (resolve-targets cluster node)
          vm (:vm-id (first nodes))]
      (when-not (= 1 (count nodes)) (throw (ex-info "expected one :node" {})))
      [(cond-> (assoc (dissoc opts :node) :vm vm
                      :kind (case action :netem "networkNetem" :disconnect "networkLink"
                                  :block-fault "block"))
         (and (= action :block-fault) (not (:imageId opts))) (assoc :imageId (str vm "-wal.raw")))
       nil])))

(defn- native! [cluster pending {:keys [f value] :as op}]
  (locking pending
    (let [path (fault-path cluster)
          client (:api cluster)]
      (case f
        :heal (do
                (when (some? value) (throw (ex-info ":heal takes no targets" {})))
                (when-let [errors (seq (heal-native! cluster pending))]
                  (throw (ex-info (str errors) {})))
                op)
        :observe (if-let [id (first (keys @pending))]
                   (assoc op :qtr/observation (api/get! client (into path [id "observe"])))
                   (throw (ex-info "no pending fault" {})))
        :power-loss
        (let [[id request] (first @pending)]
          (when-not (and (nil? value) (= "block" (:kind request))
                         (= "volatileCache" (:mode request)))
            (throw (ex-info ":power-loss requires this nemesis's active volatileCache" {})))
          ;; The server deduplicates loss by cache ID. Keep tracking it through heal.
          (api/post! client path (assoc request :id id :mode "powerLoss"))
          (assoc op :qtr/fault-id id))
        (let [[request edges] (native-request cluster f value)
              id (str (java.util.UUID/randomUUID))]
          (when (seq @pending) (throw (ex-info "heal pending fault first" {})))
          (swap! pending assoc id request)
          (try
            (let [result (api/post! client path (assoc request :id id))]
              (when-not (and (= id (:id result)) (= "active" (:state result)))
                (throw (ex-info "fault not active" {})))
              (cond-> (assoc op :qtr/fault-id id) edges (assoc :qtr/edges edges)))
            (catch Throwable e
              ;; A lost reply may leave a live host fault. Never replay injection.
              (if (or (instance? java.net.ConnectException e)
                      (instance? java.net.http.HttpConnectTimeoutException e))
                (swap! pending dissoc id)
                (try
                  (if (absent? cluster id)
                    ;; A timed-out POST could still be in flight. Reconcile
                    ;; again on explicit heal or teardown before forgetting it.
                    (when (api/http-error? e) (swap! pending dissoc id))
                    (heal-native! cluster pending))
                  (catch Throwable _ nil)))
              (assoc op :qtr/fault-id id :qtr/error (bounded (.getMessage e))))))))))

(defrecord QtrNemesis [qtr-cluster suspended pending teardown-errors]
  nemesis/Nemesis
  (setup! [this _test]
    this)

  (invoke! [_ test operation]
    (try
      (let [action (:f operation)]
        (when-not (contains? supported-actions action)
          (throw (ex-info (str "unsupported qtr nemesis action " action)
                          {:type ::unsupported-action})))
        (if (faults action)
          (cond
            (:managed-run? qtr-cluster) (native! qtr-cluster pending (assoc operation :type :info))
            (#{:partition :heal} action)
            (partition/invoke! test pending #(resolve-targets qtr-cluster %)
                               (assoc operation :type :info))
            :else (throw (ex-info "fault requires managed run" {})))
          (loop [remaining (resolve-targets qtr-cluster (:value operation))
                 completed []]
            (if-let [{:keys [vm-id logical-node] :as target} (first remaining)]
              (do
                ;; A timed-out response may still mean qtr applied the suspend.
                ;; Conservatively retain it so teardown retries idempotent resume.
                (when (= :suspend action)
                  (swap! suspended conj vm-id))
                (let [failure (try
                                (api/post! (:api qtr-cluster)
                                           ["vms" vm-id (name action)] nil)
                                (when (= :resume action)
                                  (swap! suspended disj vm-id))
                                nil
                                (catch Throwable throwable throwable))]
                  (if failure
                    (assoc operation
                           :type :info
                           :qtr/logical-nodes (mapv :logical-node completed)
                           :qtr/vms (mapv :vm-id completed)
                           :qtr/ambiguous-target {:logical-node logical-node
                                                  :vm-id vm-id}
                           :qtr/error (bounded (.getMessage ^Throwable failure)))
                    (recur (rest remaining) (conj completed target)))))
              (assoc operation
                     :type :info
                     :qtr/logical-nodes (mapv :logical-node completed)
                     :qtr/vms (mapv :vm-id completed))))))
      (catch Throwable throwable
        (assoc operation
               :type :info
               :qtr/error (bounded (.getMessage throwable))))))

  (teardown! [_ test]
    (reset! teardown-errors [])
    (doseq [vm-id (sort @suspended)]
      (try
        (api/post! (:api qtr-cluster) ["vms" vm-id "resume"] nil)
        (swap! suspended disj vm-id)
        (catch Throwable throwable
          (swap! teardown-errors conj
                 {:vm-id vm-id :message (bounded (.getMessage throwable))}))))
    (locking pending
      (doseq [error (if (:managed-run? qtr-cluster)
                      (heal-native! qtr-cluster pending)
                      (partition/heal! test pending))]
        (swap! teardown-errors conj (update error :message bounded))))
    nil))

(defn qtr-nemesis
  "Creates a nemesis for lifecycle actions, partitions, and managed host faults.

  Lifecycle targets and partition groups use logical names or discovered
   addresses. :heal removes the pending fault and takes no targets."
  [qtr-cluster]
  (->QtrNemesis qtr-cluster (atom #{}) (atom {}) (atom [])))

(defn teardown-diagnostics
  "Returns bounded diagnostics from the last best-effort nemesis teardown."
  [qtr-nemesis]
  @(:teardown-errors qtr-nemesis))
