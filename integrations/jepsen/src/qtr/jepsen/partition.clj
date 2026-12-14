(ns qtr.jepsen.partition
  "Directed IPv4 packet loss in disposable qtr guests."
  (:require [clojure.string :as str]
            [jepsen.control :as control]))

(defn- ipv4? [address]
  (and (string? address)
       (re-matches #"(?:0|[1-9]\d{0,2})(?:\.(?:0|[1-9]\d{0,2})){3}" address)
       (every? #(<= (Long/parseLong %) 255) (str/split address #"\."))))

(defn- plan [resolve-nodes {:keys [from to direction] :as value}]
  (when-not (and (map? value)
                 (= #{:from :to :direction} (set (keys value)))
                 (#{:one-way :both} direction))
    (throw (ex-info "partition requires :from, :to and :direction (:one-way or :both)" {})))
  (let [sources (resolve-nodes from)
        destinations (resolve-nodes to)
        addresses (map :address (concat sources destinations))]
    (when-not (and (every? ipv4? addresses) (apply distinct? addresses))
      (throw (ex-info "partition requires disjoint groups with valid IPv4 addresses" {})))
    (concat (for [source sources] [source destinations])
            (when (= :both direction)
              (for [source destinations] [source sources])))))

(defn exec! [test address batch]
  (control/with-node test address
    (control/exec :sudo :-n :nft batch)))

(defn- rules [table peers]
  (let [rule (str "add rule ip " table " out ")]
    (str "create table ip " table "; "
         "add chain ip " table " out { type filter hook output priority -10; }; "
         rule "tcp sport 22 return; "
         rule "tcp dport 22 return; "
         rule "ip daddr { " (str/join ", " (map :address peers)) " } drop")))

(defn heal! [test pending]
  (reduce
   (fn [errors [{:keys [address vm-id] :as node} table]]
     (try
       ;; One transaction also succeeds if injection failed or the guest rebooted.
       (exec! test address (str "add table ip " table "; delete table ip " table))
       (swap! pending dissoc node)
       errors
       (catch Throwable e
         (conj errors {:vm-id vm-id :message (.getMessage e)}))))
   [] @pending))

(defn invoke! [test pending resolve-nodes {:keys [f value] :as op}]
  (locking pending
    (if (= :heal f)
      (do
        (when (some? value)
          (throw (ex-info ":heal takes no targets" {})))
        (when-let [errors (seq (heal! test pending))]
          (throw (ex-info (str "retry :heal for " (mapv :vm-id errors)) {})))
        op)
      (let [links (plan resolve-nodes value)
            table (str "qtr_" (str/replace (str (random-uuid)) "-" ""))]
        (when (seq @pending)
          (throw (ex-info "heal the current partition before injecting another" {})))
        (try
          (doseq [[source peers] links]
            ;; A lost SSH reply does not mean the transaction failed.
            (swap! pending assoc source table)
            (exec! test (:address source) (rules table peers)))
          (assoc op :qtr/edges
                 (vec (for [[source peers] links peer peers]
                        [(:logical-node source) (:logical-node peer)])))
          (catch Throwable e
            (if-let [errors (seq (heal! test pending))]
              (throw (ex-info (str "partition failed; retry :heal for " (mapv :vm-id errors)
                                   ": " (.getMessage e)) {} e))
              (throw e))))))))
