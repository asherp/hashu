//! Redemptions whose pool sends the hashrate back to the same mine.
//!
//! A holder redeems to a pool URL that is really a proxy pointing at this
//! mine's own Stratum port. The mine's rig mines for the redemption, its
//! work comes back in as a new connection under the redemption's worker
//! name (and password), and is treated by who that says it is:
//!
//! - a stranger, or a name like the operator's rigs without the operator
//!   secret: never borrowed; it idles on the default pool under its own
//!   name and the redemption fills with it;
//! - the operator's secret or a registered supplier's: the mine sees its
//!   own redemption's worker name and does not borrow it, so the work is
//!   neither borrowed again (a loop of connections) nor counted twice.
//!
//! Topology (all on 127.0.0.1):
//!     miner ⇄ mine ⇄ loop proxy ⇄ mine ⇄ { default pool | redeemer pool }
//!
//! Plus two mines: a miner buys hashes from one mine and redeems them to
//! its own supplier login on another (reselling), and two mines whose
//! redemptions feed each other through supplier logins at each other.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger, RedemptionState};
use hashu_proxy::credit::{CreditContext, ShareCrediter};
use hashu_proxy::home::HomeConfig;
use hashu_proxy::router::{Router, SwitchMode};
use hashu_proxy::stratum::run_routed_listener;
use hashu_proxy::suppliers::secret_hash;
use hashu_proxy::suppliers::SupplierRegistry;
use hashu_proxy::ProxyMetrics;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(5);
const HASH32_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";
/// One share at this difficulty is 2^40 hashes = 1 TiH.
const DIFF_1_TIH: f64 = 256.0;

type Seen = mpsc::UnboundedSender<(&'static str, String, String)>;

/// A pool that answers subscribe/authorize, then sends `difficulty` and
/// one job, and accepts every submit. Reports each authorize and submit.
async fn fake_pool(name: &'static str, difficulty: f64, seen: Seen) -> String {
    pool_with(name, difficulty, seen, false).await
}

/// Like [`fake_pool`]; with `reconnect`, the pool also tells the rig to
/// go to `elsewhere.example:3333` right after its first job.
async fn pool_with(name: &'static str, difficulty: f64, seen: Seen, reconnect: bool) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (sock, _) = l.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                while br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                        line.clear();
                        continue;
                    };
                    let id = v["id"].clone();
                    let method = v["method"].as_str().unwrap_or_default().to_string();
                    let mut out = Vec::new();
                    match method.as_str() {
                        "mining.subscribe" => {
                            out.push(serde_json::json!({"id": id, "result": [[], "abcdef01", 4], "error": null}));
                        }
                        "mining.authorize" | "mining.submit" => {
                            let worker = v["params"][0].as_str().unwrap_or_default().to_string();
                            let _ = seen.send((name, method.clone(), worker));
                            out.push(serde_json::json!({"id": id, "result": true, "error": null}));
                            if method == "mining.authorize" {
                                out.push(serde_json::json!({"id": null, "method": "mining.set_difficulty", "params": [difficulty]}));
                                out.push(serde_json::json!({"id": null, "method": "mining.notify", "params": [
                                    "job1", HASH32_HEX, "aabbccdd", "11223344", [], "20000000", "1d00ffff", "60000000", true
                                ]}));
                                if reconnect {
                                    out.push(serde_json::json!({"id": null, "method": "client.reconnect", "params": ["elsewhere.example", 3333, 0]}));
                                }
                            }
                        }
                        _ => {}
                    }
                    for o in out {
                        if w.write_all(format!("{o}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    line.clear();
                }
            });
        }
    });
    addr
}

/// A plain TCP proxy that forwards every connection to `target` (the
/// mine): the "pool" a looping redeemer names. Counts connections.
async fn loop_proxy(target: String) -> (String, Arc<AtomicU64>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let count = Arc::new(AtomicU64::new(0));
    let c = count.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut down, _)) = l.accept().await else {
                return;
            };
            c.fetch_add(1, Ordering::SeqCst);
            let target = target.clone();
            tokio::spawn(async move {
                if let Ok(mut up) = TcpStream::connect(&target).await {
                    let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                }
            });
        }
    });
    (addr, count)
}

struct Miner {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
    user: String,
    /// The latest job id the proxy sent: shares are submitted on it, as a
    /// rig does.
    job: String,
    /// Lines read ahead (by `submit`) and not yet returned.
    buf: std::collections::VecDeque<String>,
}

impl Miner {
    async fn send(&mut self, s: &str) {
        self.w.write_all(format!("{s}\n").as_bytes()).await.unwrap();
    }

    async fn line(&mut self) -> Option<String> {
        if let Some(l) = self.buf.pop_front() {
            return Some(l);
        }
        let mut s = String::new();
        let n = timeout(T, self.r.read_line(&mut s))
            .await
            .expect("timed out reading from proxy")
            .unwrap_or(0);
        (n > 0).then(|| self.seen(s))
    }

    async fn try_line(&mut self, wait: Duration) -> Option<String> {
        if let Some(l) = self.buf.pop_front() {
            return Some(l);
        }
        self.read_ahead(wait).await
    }

    async fn read_ahead(&mut self, wait: Duration) -> Option<String> {
        let mut s = String::new();
        match timeout(wait, self.r.read_line(&mut s)).await {
            Ok(Ok(n)) if n > 0 => Some(self.seen(s)),
            _ => None,
        }
    }

    /// Note a line's job id, if it is a notify.
    fn seen(&mut self, l: String) -> String {
        if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
            if v["method"] == "mining.notify" {
                if let Some(j) = v["params"][0].as_str() {
                    self.job = j.to_string();
                }
            }
        }
        l
    }

    async fn submit(&mut self, id: u32) {
        // Take in any job the proxy already sent, as a rig would have.
        while let Some(l) = self.read_ahead(Duration::from_millis(50)).await {
            self.buf.push_back(l);
        }
        let (user, job) = (self.user.clone(), self.job.clone());
        self.send(&format!(
            r#"{{"id":{id},"method":"mining.submit","params":["{user}","{job}","00000000","60000000","{id:08x}"]}}"#
        ))
        .await;
    }

    async fn wait_closed(&mut self) {
        while self.line().await.is_some() {}
    }
}

/// The mine's ledger, router and listen address.
struct Mine {
    addr: String,
    router: Arc<Router>,
    ledger: Arc<RedemptionLedger>,
}

/// The password of the operator's rigs.
const OP: &str = "pw=op-secret";

/// A mine like the live one: rigs named `asherp.*`
/// (`HASHU_OPERATOR_WORKER`) and proven with [`OP`], supplier `bob`
/// (secret `bobsecret`), Reconnect switching.
async fn mine(default_pool: String) -> Mine {
    mine_with(default_pool, SwitchMode::Reconnect, &[("bob", "bobsecret")]).await
}

async fn mine_with(default_pool: String, mode: SwitchMode, suppliers: &[(&str, &str)]) -> Mine {
    let ledger = Arc::new(RedemptionLedger::new());
    let home = HomeConfig {
        operator_worker: Some("asherp".into()),
        operator_secret_sha256: Some(secret_hash("op-secret")),
        ..HomeConfig::off()
    };
    let router = Arc::new(
        Router::new(default_pool, ledger.clone())
            // Test pools (and the loop proxy) run on loopback.
            .with_private_pools(true)
            .with_home_pools(home)
            .with_suppliers(Arc::new(SupplierRegistry::from_secrets(
                suppliers.iter().copied(),
            )))
            .with_switch_mode(mode),
    );
    let credit = CreditContext::new(Arc::new(ShareCrediter::new(ledger.clone())), router.clone());
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    tokio::spawn(run_routed_listener(
        addr,
        router.clone(),
        Arc::new(ProxyMetrics::default()),
        Some(credit),
        Duration::from_millis(50),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    Mine {
        addr: addr.to_string(),
        router,
        ledger,
    }
}

/// Rig labels the router has on redemption `id`, sorted.
fn rigs_on(m: &Mine, id: &RedemptionId) -> Vec<String> {
    let mut v: Vec<String> = m
        .router
        .rigs_by_redemption()
        .remove(id)
        .unwrap_or_default()
        .into_iter()
        .map(|(r, _)| r)
        .collect();
    v.sort();
    v
}

type Rx = mpsc::UnboundedReceiver<(&'static str, String, String)>;

/// Everything the fake pools reported in the next 300 ms.
async fn drain(seen: &mut Rx) -> Vec<(&'static str, String, String)> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut out = Vec::new();
    while let Ok(x) = seen.try_recv() {
        out.push(x);
    }
    out
}

fn auth(pool: &'static str, worker: &str) -> (&'static str, String, String) {
    (pool, "mining.authorize".into(), worker.into())
}

fn submit(pool: &'static str, worker: &str) -> (&'static str, String, String) {
    (pool, "mining.submit".into(), worker.into())
}

/// A redemption of `tih` to the loop proxy `lp` as `worker`, with the
/// pool password `pw`.
fn looped(id: u8, tih: u64, lp: &str, worker: &str, pw: Option<&str>) -> Redemption {
    Redemption::new(
        RedemptionId::from_bytes([id; 16]),
        tih,
        format!("stratum+tcp://{lp}"),
        worker.into(),
    )
    .with_password(pw.map(str::to_string))
}

fn rid(n: u8) -> RedemptionId {
    RedemptionId::from_bytes([n; 16])
}

/// An operator rig on the mine, idle on its default pool.
async fn operator_rig(m: &Mine, seen: &mut Rx, user: &str) -> Miner {
    let rig = Miner::connect_with(&m.addr, user, OP).await;
    drain(seen).await;
    rig
}

/// The rig was moved onto a redemption: Reconnect mode drops it and it
/// reconnects.
async fn moved(mut rig: Miner, addr: &str) -> Miner {
    rig.wait_closed().await;
    Miner::connect_with(addr, &rig.user, OP).await
}

/// Submit `n` shares and check each is accepted (skipping the jobs and
/// difficulty a seamless switch sends in between).
async fn mine_shares(rig: &mut Miner, first: u32, n: u32) {
    for i in 0..n {
        let id = first + i;
        rig.submit(id).await;
        loop {
            let l = rig.line().await.expect("answer to the share");
            assert!(
                !l.contains("client.reconnect"),
                "a pool sent the rig away: {l}"
            );
            let v: Value = serde_json::from_str(l.trim()).unwrap();
            if v["id"] == id {
                assert_eq!(v["result"], true, "{l}");
                break;
            }
        }
    }
}

/// Redeem `tih` through a loop proxy as `worker`/`pw` and mine it with one
/// operator rig: the default pool must see the work under `worker`, with
/// exactly one connection through the loop, and the redemption fill.
async fn loop_fills_once(mode: SwitchMode, worker: &str, pw: Option<&str>) {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let default_pool = fake_pool("default", DIFF_1_TIH, tx).await;
    let m = mine_with(default_pool, mode, &[("bob", "bobsecret")]).await;
    let (lp, conns) = loop_proxy(m.addr.clone()).await;
    let rig = operator_rig(&m, &mut seen, "asherp.bitaxe").await;

    m.ledger.open(looped(1, 3, &lp, worker, pw)).unwrap();
    let mut rig = match mode {
        SwitchMode::Reconnect => moved(rig, &m.addr).await,
        // Switched in place behind the rig's open socket.
        SwitchMode::Seamless => rig,
    };
    assert_eq!(drain(&mut seen).await, vec![auth("default", worker)]);
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "one connection through the loop"
    );
    assert_eq!(
        rigs_on(&m, &rid(1)),
        vec!["asherp.bitaxe".to_string()],
        "{mode:?}"
    );

    mine_shares(&mut rig, 10, 3).await;
    let submits: Vec<_> = drain(&mut seen)
        .await
        .into_iter()
        .filter(|s| s.1 == "mining.submit")
        .collect();
    assert_eq!(submits, vec![submit("default", worker); 3], "{mode:?}");
    let r = m.ledger.get(&rid(1)).unwrap();
    assert_eq!(r.state, RedemptionState::Completed);
    assert_eq!(r.delivered_tih(), 3);
    assert_eq!(conns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stranger_name_idles_on_the_default_pool_and_fills_the_redemption() {
    loop_fills_once(SwitchMode::Reconnect, "mallory.rig", None).await;
}

#[tokio::test]
async fn operator_name_without_the_secret_is_a_stranger() {
    // Anyone can name a worker like the operator's rigs.
    loop_fills_once(SwitchMode::Reconnect, "asherp.loop", None).await;
    loop_fills_once(SwitchMode::Seamless, "asherp.loop", None).await;
}

#[tokio::test]
async fn operator_secret_onto_its_own_redemption_is_not_borrowed_again() {
    // Only the operator knows the secret: an accidental loop.
    loop_fills_once(SwitchMode::Reconnect, "asherp.loop", Some(OP)).await;
    loop_fills_once(SwitchMode::Seamless, "asherp.loop", Some(OP)).await;
}

#[tokio::test]
async fn supplier_name_back_on_the_same_mine_counts_for_nobody() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let default_pool = fake_pool("default", DIFF_1_TIH, tx).await;
    let m = mine(default_pool).await;
    let (lp, _conns) = loop_proxy(m.addr.clone()).await;
    let rig = operator_rig(&m, &mut seen, "asherp.bitaxe").await;

    m.ledger
        .open(looped(1, 1_000, &lp, "bob.rig", Some("pw=bobsecret")))
        .unwrap();
    let mut rig = moved(rig, &m.addr).await;
    assert_eq!(drain(&mut seen).await, vec![auth("default", "bob.rig")]);
    mine_shares(&mut rig, 10, 4).await;
    assert_eq!(m.ledger.get(&rid(1)).unwrap().delivered_tih(), 4);
    // The work is the operator's, not also bob's: bob's mint can't sell
    // against it.
    assert!(m
        .router
        .suppliers()
        .iter()
        .all(|v| v.supplier != "bob" || !v.verified));
    assert_eq!(m.router.supplier_hashrate("bob"), 0.0);
}

#[tokio::test]
async fn looped_order_never_fills_another_order() {
    for pw in [None, Some(OP)] {
        let (tx, mut seen) = mpsc::unbounded_channel();
        let default_pool = fake_pool("default", DIFF_1_TIH, tx.clone()).await;
        let alice_pool = fake_pool("alice", DIFF_1_TIH, tx).await;
        let m = mine(default_pool).await;
        let (lp, conns) = loop_proxy(m.addr.clone()).await;
        let bitaxe = operator_rig(&m, &mut seen, "asherp.bitaxe").await;

        // Alice's honest redemption, then one that loops back.
        m.ledger
            .open(Redemption::new(
                rid(1),
                100,
                format!("stratum+tcp://{alice_pool}"),
                "alice.rig".into(),
            ))
            .unwrap();
        m.ledger
            .open(looped(2, 100, &lp, "asherp.loop", pw))
            .unwrap();
        let _bitaxe = moved(bitaxe, &m.addr).await;
        assert_eq!(drain(&mut seen).await, vec![auth("alice", "alice.rig")]);

        // A second rig goes to the looped order; its work comes back and
        // idles on the default pool instead of going to Alice.
        let mut s19 = Miner::connect_with(&m.addr, "asherp.s19", OP).await;
        assert_eq!(drain(&mut seen).await, vec![auth("default", "asherp.loop")]);
        assert_eq!(conns.load(Ordering::SeqCst), 1);
        assert_eq!(rigs_on(&m, &rid(2)), vec!["asherp.s19".to_string()]);
        assert_eq!(rigs_on(&m, &rid(1)), vec!["asherp.bitaxe".to_string()]);

        mine_shares(&mut s19, 20, 3).await;
        assert_eq!(
            drain(&mut seen).await,
            vec![submit("default", "asherp.loop"); 3]
        );
        // Each share fills one order: the looped one.
        assert_eq!(m.ledger.get(&rid(1)).unwrap().delivered_tih(), 0);
        assert_eq!(m.ledger.get(&rid(2)).unwrap().delivered_tih(), 3);
    }
}

#[tokio::test]
async fn a_pool_cannot_send_the_rig_elsewhere() {
    for mode in [SwitchMode::Reconnect, SwitchMode::Seamless] {
        let (tx, mut seen) = mpsc::unbounded_channel();
        let default_pool = pool_with("default", DIFF_1_TIH, tx.clone(), true).await;
        let redeemer = pool_with("redeemer", DIFF_1_TIH, tx, true).await;
        let m = mine_with(default_pool, mode, &[]).await;
        // On the default pool: its reconnect never reaches the rig.
        let mut rig = Miner::connect_with(&m.addr, "asherp.bitaxe", OP).await;
        assert!(
            rig.try_line(Duration::from_millis(300)).await.is_none(),
            "{mode:?}"
        );
        drain(&mut seen).await;

        m.ledger
            .open(Redemption::new(
                rid(1),
                3,
                format!("stratum+tcp://{redeemer}"),
                "alice.rig".into(),
            ))
            .unwrap();
        let mut rig = match mode {
            SwitchMode::Reconnect => moved(rig, &m.addr).await,
            SwitchMode::Seamless => rig,
        };
        assert_eq!(drain(&mut seen).await, vec![auth("redeemer", "alice.rig")]);
        // On the redeemer's pool: the rig stays and keeps mining there.
        mine_shares(&mut rig, 10, 3).await;
        let r = m.ledger.get(&rid(1)).unwrap();
        assert_eq!(r.state, RedemptionState::Completed, "{mode:?}");
        // Nothing the rig read was a reconnect (mine_shares checks the
        // lines it read; read what is left).
        while let Some(l) = rig.try_line(Duration::from_millis(300)).await {
            assert!(!l.contains("client.reconnect"), "{mode:?}: {l}");
        }
    }
}

#[tokio::test]
async fn reselling_to_another_mine_counts_only_while_the_redemption_lasts() {
    // Miner A buys hashes from mine B and redeems them to its own
    // supplier login on mine A.
    let (tx, mut seen) = mpsc::unbounded_channel();
    let pool_b = fake_pool("default-b", DIFF_1_TIH, tx.clone()).await;
    let pool_a = fake_pool("default-a", DIFF_1_TIH, tx).await;
    let mine_b = mine_with(pool_b, SwitchMode::Reconnect, &[]).await;
    let mine_a = mine_with(pool_a, SwitchMode::Reconnect, &[("minera", "asecret")]).await;
    let rig = operator_rig(&mine_b, &mut seen, "asherp.bitaxe").await;

    let id = rid(1);
    mine_b
        .ledger
        .open(
            Redemption::new(
                id,
                12,
                format!("stratum+tcp://{}", mine_a.addr),
                "minera.resold".into(),
            )
            .with_password(Some("pw=asecret".into())),
        )
        .unwrap();
    let mut rig = moved(rig, &mine_b.addr).await;
    // Mine A sees a verified supplier rig, idling on its default pool
    // until mine A sells minera's hashes.
    assert_eq!(
        drain(&mut seen).await,
        vec![auth("default-a", "minera.resold")]
    );
    // Shares for 10 s, so mine A trusts the rig's hashrate.
    for i in 0..11 {
        rig.submit(10 + i).await;
        assert!(rig.line().await.unwrap().contains("true"));
        tokio::time::sleep(Duration::from_millis(950)).await;
    }
    let resold = mine_a.router.supplier_hashrate("minera");
    assert!(resold > 0.0, "minera hashrate {resold}");
    assert!(mine_a
        .router
        .suppliers()
        .iter()
        .any(|v| v.supplier == "minera" && v.verified && v.connections == 1));

    // The 12th share fills mine B's redemption: the rig goes home and
    // the resold rig is gone from mine A.
    rig.submit(30).await;
    assert!(rig.line().await.unwrap().contains("true"));
    rig.wait_closed().await;
    assert_eq!(
        mine_b.ledger.get(&id).unwrap().state,
        RedemptionState::Completed
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mine_a.router.supplier_hashrate("minera"), 0.0);
    assert!(mine_a
        .router
        .suppliers()
        .iter()
        .all(|v| v.supplier != "minera" || v.connections == 0));
}

#[tokio::test]
async fn reselling_works_between_two_seamless_mines() {
    // Both mines switch rigs in place: the selling mine's handshake with
    // the reselling mine uses the same request ids the reselling mine
    // uses for its own pools.
    let (tx, mut seen) = mpsc::unbounded_channel();
    let pool_b = fake_pool("default-b", DIFF_1_TIH, tx.clone()).await;
    let pool_a = fake_pool("default-a", DIFF_1_TIH, tx).await;
    let mine_b = mine_with(pool_b, SwitchMode::Seamless, &[]).await;
    let mine_a = mine_with(pool_a, SwitchMode::Seamless, &[("minera", "asecret")]).await;
    let mut rig = operator_rig(&mine_b, &mut seen, "asherp.bitaxe").await;

    mine_b
        .ledger
        .open(
            Redemption::new(
                rid(1),
                3,
                format!("stratum+tcp://{}", mine_a.addr),
                "minera.resold".into(),
            )
            .with_password(Some("pw=asecret".into())),
        )
        .unwrap();
    assert_eq!(
        drain(&mut seen).await,
        vec![auth("default-a", "minera.resold")]
    );
    assert_eq!(rigs_on(&mine_b, &rid(1)), vec!["asherp.bitaxe".to_string()]);
    mine_shares(&mut rig, 10, 3).await;
    let submits: Vec<_> = drain(&mut seen)
        .await
        .into_iter()
        .filter(|s| s.1 == "mining.submit")
        .collect();
    assert_eq!(submits, vec![submit("default-a", "minera.resold"); 3]);
    assert_eq!(
        mine_b.ledger.get(&rid(1)).unwrap().state,
        RedemptionState::Completed
    );
}

#[tokio::test]
async fn two_mines_reselling_to_each_other_loop() {
    // Mine X's order goes to mine Y as supplier xs; Y sells xs's hashes
    // back to X as supplier ys; X sells ys's hashes to Y again. Neither
    // mine can see the loop: each only sees its own redemptions' names.
    // It takes a supplier login at each mine.
    let (tx, mut seen) = mpsc::unbounded_channel();
    let pool_x = fake_pool("default-x", DIFF_1_TIH, tx.clone()).await;
    let pool_y = fake_pool("default-y", DIFF_1_TIH, tx).await;
    let x = mine_with(pool_x, SwitchMode::Reconnect, &[("ys", "ysecret")]).await;
    let y = mine_with(pool_y, SwitchMode::Reconnect, &[("xs", "xsecret")]).await;
    let mut rig = operator_rig(&x, &mut seen, "asherp.bitaxe").await;

    let to = |addr: &str, worker: &str, pw: &str, id: u8, supplier: Option<&str>| {
        Redemption::new(rid(id), 100, format!("stratum+tcp://{addr}"), worker.into())
            .with_password(Some(format!("pw={pw}")))
            .with_supplier(supplier.map(str::to_string))
    };
    x.ledger
        .open(to(&y.addr, "xs.a", "xsecret", 1, None))
        .unwrap();
    y.ledger
        .open(to(&x.addr, "ys.b", "ysecret", 2, Some("xs")))
        .unwrap();
    x.ledger
        .open(to(&y.addr, "xs.c", "xsecret", 3, Some("ys")))
        .unwrap();
    rig.wait_closed().await;
    let sock = TcpStream::connect(&x.addr).await.unwrap();
    let (r, w) = sock.into_split();
    let mut rig = Miner {
        r: BufReader::new(r),
        w,
        user: "asherp.bitaxe".into(),
        job: "job1".into(),
        buf: Default::default(),
    };
    rig.send(r#"{"id":1,"method":"mining.subscribe","params":["test/1.0"]}"#)
        .await;
    rig.send(&format!(
        r#"{{"id":2,"method":"mining.authorize","params":["asherp.bitaxe","{OP}"]}}"#
    ))
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Today: X's order 3 and Y's order 2 keep borrowing each other's
    // work, hundreds of connections each way in a second...
    assert!(
        rigs_on(&x, &rid(3)).len() > 100,
        "x order 3: {}",
        rigs_on(&x, &rid(3)).len()
    );
    assert!(
        rigs_on(&y, &rid(2)).len() > 100,
        "y order 2: {}",
        rigs_on(&y, &rid(2)).len()
    );
    // ...the rig gets no work and no pool sees any.
    assert!(rig.try_line(Duration::from_secs(1)).await.is_none());
    assert!(drain(&mut seen).await.is_empty());
    assert_eq!(x.ledger.get(&rid(1)).unwrap().delivered_tih(), 0);
    assert_eq!(y.ledger.get(&rid(2)).unwrap().delivered_tih(), 0);
}

impl Miner {
    /// Connect, subscribe and authorize as `user` with `password`, and
    /// read through the pool's difficulty + job so the session is ready.
    async fn connect_with(proxy: &str, user: &str, password: &str) -> Self {
        let sock = TcpStream::connect(proxy).await.unwrap();
        let (r, w) = sock.into_split();
        let mut m = Miner {
            r: BufReader::new(r),
            w,
            user: user.into(),
            job: "job1".into(),
            buf: Default::default(),
        };
        m.send(r#"{"id":1,"method":"mining.subscribe","params":["test/1.0"]}"#)
            .await;
        m.send(&format!(
            r#"{{"id":2,"method":"mining.authorize","params":["{user}","{password}"]}}"#
        ))
        .await;
        for _ in 0..4 {
            m.line().await.expect("pool reply");
        }
        m
    }
}
