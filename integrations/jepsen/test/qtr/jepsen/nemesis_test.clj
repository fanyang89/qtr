(ns qtr.jepsen.nemesis-test
  (:require [clojure.test :refer :all]
            [jepsen.control :as control]
            [jepsen.nemesis :as nemesis]
            [qtr.jepsen.api :as api]
            [qtr.jepsen.cluster :as cluster]
            [qtr.jepsen.nemesis :as qtr-nemesis]
            [qtr.jepsen.partition :as partition]))

(defrecord FakeApi [calls handler]
  api/QtrApi
  (request! [_ method path body]
    (let [call {:method method :path (vec path) :body body}]
      (swap! calls conj call)
      (handler call)))
  (request! [_ method path body timeout-ms]
    (let [call {:method method :path (vec path) :body body
                :timeout-ms timeout-ms}]
      (swap! calls conj call)
      (handler call))))

(defn test-cluster [qtr]
  (cluster/->Cluster
   qtr
   "run-123"
   (atom [])
   (atom {"n1" {:logical-node "n1" :vm-id "run-123-n1" :address "192.0.2.11"}
          "n2" {:logical-node "n2" :vm-id "run-123-n2" :address "192.0.2.12"}})
   ["n1" "n2"]
   {}
   (Object.)
   (atom false)))

(deftest managed-faults-are-scoped-to-this-nemesis
  (let [calls (atom [])
        qtr (->FakeApi calls (fn [{:keys [path body]}]
                               (case (last path)
                                 "observe" {:activeOnHost true}
                                 "heal" {:state "healed"}
                                 "faults" {:state "active" :id (:id body)})))
        subject (qtr-nemesis/qtr-nemesis (assoc (test-cluster qtr) :managed-run? true))
        invoke #(nemesis/invoke! subject {} %)]
    (doseq [[op kind] [[:disconnect "networkLink"] [:netem "networkNetem"]]]
      (let [result (invoke {:f op :value (cond-> {:node "n1"} (= op :netem) (assoc :delayMs 40))})]
        (is (= kind (:kind (:body (last @calls)))))
        (is (:qtr/fault-id result))
        (is (:activeOnHost (:qtr/observation (invoke {:f :observe}))))
        (invoke {:f :heal})
        (is (= ["runs" "run-123" "faults" (:qtr/fault-id result) "heal"]
               (:path (last @calls))))))
    (is (:qtr/error (invoke {:f :power-loss})))
    (let [cache (invoke {:f :block-fault :value {:node "192.0.2.12" :mode "volatileCache"}})]
      (is (= "run-123-n2-wal.raw" (get-in (last @calls) [:body :imageId])))
      (is (= (:qtr/fault-id cache) (:qtr/fault-id (invoke {:f :power-loss}))))
      (is (= "powerLoss" (get-in (last @calls) [:body :mode])))
      (is (nil? (:qtr/error (invoke {:f :heal})))))))

(deftest managed-connection-failure-does-not-block-new-faults
  (let [attempts (atom 0)
        qtr (->FakeApi (atom []) (fn [{:keys [body]}]
                                   (if (= 1 (swap! attempts inc))
                                     (throw (java.net.ConnectException. "refused"))
                                     {:id (:id body) :state "active"})))
        subject (qtr-nemesis/qtr-nemesis (assoc (test-cluster qtr) :managed-run? true))
        inject #(nemesis/invoke! subject {} {:f :disconnect :value {:node "n1"}})]
    (is (= "refused" (:qtr/error (inject))))
    (is (nil? (:qtr/error (inject))))
    (is (= 2 @attempts))))

(deftest managed-ambiguous-request-needs-confirmed-absence
  (let [available (atom true)
        attempts (atom 0)
        qtr (->FakeApi (atom []) (fn [{:keys [method path body]}]
                                   (cond
                                     (= method :get) (if @available [] (throw (Exception. "offline")))
                                     (= "heal" (last path))
                                     (throw (ex-info "missing" {:type ::api/http-error :status 404}))
                                     (= 1 (swap! attempts inc)) (throw (java.io.IOException. "lost"))
                                     :else {:id (:id body) :state "active"})))
        subject (qtr-nemesis/qtr-nemesis (assoc (test-cluster qtr) :managed-run? true))
        inject #(nemesis/invoke! subject {} {:f :disconnect :value {:node "n1"}})]
    (is (= "lost" (:qtr/error (inject))))
    (reset! available false)
    (is (:qtr/error (nemesis/invoke! subject {} {:f :heal})))
    (is (= "heal pending fault first" (:qtr/error (inject))))
    (reset! available true)
    (is (nil? (:qtr/error (nemesis/invoke! subject {} {:f :heal}))))
    (is (nil? (:qtr/error (inject))))))

(deftest managed-lost-response-and-teardown
  (let [calls (atom [])
        id (atom nil)
        retries (atom 0)
        qtr (->FakeApi calls (fn [{:keys [method path body]}]
                               (cond
                                 (= method :get) [{:id @id}]
                                 (= "heal" (last path))
                                 (if (= 1 (swap! retries inc))
                                   (throw (Exception. "lost heal"))
                                   {:state "healed"})
                                 :else (do (reset! id (:id body))
                                           (throw (Exception. "lost injection"))))))
        subject (qtr-nemesis/qtr-nemesis (assoc (test-cluster qtr) :managed-run? true))
        result (nemesis/invoke! subject {} {:f :partition :value {:from "n1" :to "n2"
                                                                 :direction :both :ports [2380]}})]
    (is (= "lost injection" (:qtr/error result)))
    (is (= ["run-123-n1"] (get-in @calls [0 :body :from])))
    (is (= [2380] (get-in @calls [0 :body :ports])))
    (nemesis/teardown! subject {})
    (nemesis/teardown! subject {})
    (is (= 2 @retries))
    (is (= ["runs" "run-123" "faults" @id "heal"] (:path (last @calls))))))

(deftest invokes-explicit-logical-and-address-targets
  (let [qtr (->FakeApi (atom []) (constantly nil))
        subject (qtr-nemesis/qtr-nemesis (test-cluster qtr))
        operation {:type :invoke :f :suspend :value ["n1" "192.0.2.12" "n1"]
                   :custom "preserved"}
        result (nemesis/invoke! subject {} operation)]
    (is (= :info (:type result)))
    (is (= "preserved" (:custom result)))
    (is (= (:value operation) (:value result)))
    (is (= ["n1" "n2"] (:qtr/logical-nodes result)))
    (is (= [["vms" "run-123-n1" "suspend"]
            ["vms" "run-123-n2" "suspend"]]
           (mapv :path @(:calls qtr))))
    (nemesis/teardown! subject {})
    (is (= [["vms" "run-123-n1" "resume"]
            ["vms" "run-123-n2" "resume"]]
           (mapv :path (drop 2 @(:calls qtr)))))))

(deftest rejects-ambiguous-and-unsupported-operations-without-random-targets
  (let [qtr (->FakeApi (atom []) (constantly nil))
        subject (qtr-nemesis/qtr-nemesis (test-cluster qtr))]
    (doseq [operation [{:type :invoke :f :reset :value nil}
                       {:type :invoke :f :reset :value []}
                       {:type :invoke :f :reset :value "missing"}
                        {:type :invoke :f :unknown :value "n1"}]]
      (let [result (nemesis/invoke! subject {} operation)]
        (is (= :info (:type result)))
        (is (string? (:qtr/error result)))
        (is (= (:value operation) (:value result)))))
    (is (empty? @(:calls qtr)))))

(deftest reports-partial-success-and-heals-ambiguous-suspend
  (let [qtr (->FakeApi
             (atom [])
             (fn [{:keys [path]}]
               (when (= ["vms" "run-123-n2" "suspend"] path)
                 (throw (ex-info "response timed out" {})))))
        subject (qtr-nemesis/qtr-nemesis (test-cluster qtr))
        result (nemesis/invoke!
                subject {}
                {:type :invoke :f :suspend :value ["n1" "n2"]})]
    (is (= :info (:type result)))
    (is (= ["n1"] (:qtr/logical-nodes result)))
    (is (= ["run-123-n1"] (:qtr/vms result)))
    (is (= {:logical-node "n2" :vm-id "run-123-n2"}
           (:qtr/ambiguous-target result)))
    (is (= "response timed out" (:qtr/error result)))
    (nemesis/teardown! subject {})
    (is (= [["vms" "run-123-n1" "resume"]
            ["vms" "run-123-n2" "resume"]]
           (mapv :path (drop 2 @(:calls qtr)))))))

(deftest tracks-suspends-and-reports-bounded-teardown-errors
  (let [qtr (->FakeApi
             (atom [])
             (fn [{:keys [path]}]
               (when (= ["vms" "run-123-n2" "resume"] path)
                 (throw (ex-info (apply str (repeat 1000 "x")) {:secret "not-returned"})))
               nil))
        subject (qtr-nemesis/qtr-nemesis (test-cluster qtr))]
    (nemesis/invoke! subject {} {:type :invoke :f :suspend :value ["n1" "n2"]})
    (nemesis/invoke! subject {} {:type :invoke :f :resume :value "n1"})
    (nemesis/teardown! subject {})
    (let [diagnostics (qtr-nemesis/teardown-diagnostics subject)]
      (is (= "run-123-n2" (:vm-id (first diagnostics))))
      (is (< (count (:message (first diagnostics))) 520))
      (is (nil? (:secret (first diagnostics)))))))

(defn three-node-subject []
  (let [cluster (test-cluster nil)]
    (swap! (:nodes cluster) assoc "n3"
           {:logical-node "n3" :vm-id "run-123-n3" :address "192.0.2.13"})
    (qtr-nemesis/qtr-nemesis cluster)))

(defn isolate [direction]
  {:f :partition :value {:from "n1" :to ["192.0.2.12" "n3" "n2"]
                         :direction direction}})

(deftest directed-partition-and-idempotent-heal
  (let [subject (three-node-subject)
        test {:sessions {"192.0.2.11" :first "192.0.2.12" :second "192.0.2.13" :third}}
        calls (atom [])]
    (with-redefs [control/exec (fn [sudo flag nft batch]
                                 (is (= [:sudo :-n :nft] [sudo flag nft]))
                                 (swap! calls conj [control/*host* batch]))]
      (is (= [["n1" "n2"] ["n1" "n3"]]
             (:qtr/edges (nemesis/invoke! subject test (isolate :one-way)))))
      (is (:qtr/error (nemesis/invoke! subject test (isolate :both))))
      (is (= ["192.0.2.11"] (mapv first @calls)))
      (let [batch (second (first @calls))
            table (second (re-find #"create table ip (qtr_[a-f0-9]+);" batch))]
        (is (re-find #"hook output.*tcp sport 22 return.*tcp dport 22 return.*ip daddr \{ 192\.0\.2\.12, 192\.0\.2\.13 \} drop" batch))
        (dotimes [_ 2]
          (is (nil? (:qtr/error (nemesis/invoke! subject test {:f :heal})))))
        (is (= [["192.0.2.11" (str "add table ip " table "; delete table ip " table)]]
               (rest @calls))))
      (reset! calls [])
      (is (= [["n1" "n2"] ["n1" "n3"] ["n2" "n1"] ["n3" "n1"]]
             (:qtr/edges (nemesis/invoke! subject test (isolate :both)))))
      (is (every? #(re-find #"ip daddr \{ 192\.0\.2\.11 \} drop" (second %))
                  (rest @calls)))
      (nemesis/teardown! subject test)
      (is (= (frequencies (map first @calls))
             {"192.0.2.11" 2 "192.0.2.12" 2 "192.0.2.13" 2})))))

(deftest validates-entire-partition-before-ssh
  (let [subject (three-node-subject)]
    (with-redefs [partition/exec! (fn [& _] (is false "unexpected guest command"))]
      (doseq [override [{:from []} {:to ["n2" nil]} {:to ["n2" "missing"]}
                        {:to "192.0.2.11"} {:direction :typo} {:port 22}]]
        (is (:qtr/error (nemesis/invoke! subject {} (update (isolate :both) :value merge override)))))
      (swap! (:nodes (:qtr-cluster subject)) assoc-in ["n3" :address] "1.2.3.4; flush ruleset")
      (is (:qtr/error (nemesis/invoke! subject {} (isolate :both)))))))

(deftest rolls-back-ambiguous-injection-and-retries-only-failed-cleanup
  (let [subject (three-node-subject)
        calls (atom [])]
    (with-redefs [partition/exec! (fn [_ host _]
                                    (swap! calls conj host)
                                    (when (= host "192.0.2.12")
                                      (throw (ex-info "SSH timeout" {}))))]
      (is (:qtr/error (nemesis/invoke! subject {} (isolate :both))))
      (is (= ["192.0.2.11" "192.0.2.12" "192.0.2.11" "192.0.2.12"] @calls))
      (nemesis/teardown! subject {})
      (is (= [{:vm-id "run-123-n2" :message "SSH timeout"}]
             (qtr-nemesis/teardown-diagnostics subject))))
    (with-redefs [partition/exec! (fn [_ host _] (is (= "192.0.2.12" host)))]
      (is (nil? (:qtr/error (nemesis/invoke! subject {} {:f :heal})))))))
