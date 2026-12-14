(ns qtr.jepsen.nemesis
  "Jepsen nemesis for explicit qtr lifecycle and guest network faults."
  (:require [jepsen.nemesis :as nemesis]
            [qtr.jepsen.api :as api]
            [qtr.jepsen.cluster :as cluster]
            [qtr.jepsen.partition :as partition]))

(def ^:private supported-actions #{:reset :reboot :suspend :resume :partition :heal})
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
        (if (#{:partition :heal} action)
          (partition/invoke! test pending #(resolve-targets qtr-cluster %)
                             (assoc operation :type :info))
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
      (doseq [error (partition/heal! test pending)]
        (swap! teardown-errors conj (update error :message bounded))))
    nil))

(defn qtr-nemesis
  "Creates a nemesis for :reset, :reboot, :suspend, :resume, :partition and :heal.

  Lifecycle targets and partition groups use logical names or discovered
  addresses. :heal removes the active partition and takes no targets."
  [qtr-cluster]
  (->QtrNemesis qtr-cluster (atom #{}) (atom {}) (atom [])))

(defn teardown-diagnostics
  "Returns bounded diagnostics from the last best-effort nemesis teardown."
  [qtr-nemesis]
  @(:teardown-errors qtr-nemesis))
