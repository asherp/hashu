//! End-to-end test of the Stratum V2 upstream.
//!
//! Topology:
//!     SV1 miner ⇄ proxy under test ⇄ mock SV2 pool (Noise + SV2 frames)
//!
//! The mock pool is built from the same SRI crates as the translator. It
//! checks the Noise handshake against its authority key, opens one
//! extended channel, sends a future job plus `SetNewPrevHash`, and then
//! acknowledges one share and rejects another. The test checks what the
//! miner sees (extranonce, notify, results) and what the pool receives
//! (worker name, rolled version, extranonce).

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use hashu_proxy::credit::{CreditContext, ShareCrediter};
use hashu_proxy::router::Router;
use hashu_proxy::stratum::{run_listener, run_routed_listener, ListenerConfig};
use hashu_proxy::upstream::normalize_upstream;
use hashu_proxy::ProxyMetrics;
use serde_json::Value;
use stratum_apps::key_utils::{Secp256k1PublicKey, Secp256k1SecretKey};
use stratum_apps::network_helpers::accept_noise_connection;
use stratum_apps::network_helpers::noise_stream::{NoiseTcpReadHalf, NoiseTcpWriteHalf};
use stratum_core::binary_sv2::{
    B032Owned, B064KOwned, GetSize, Seq0255Owned, Serialize, Str0255Owned, Sv2OptionOwned,
    U256Owned,
};
use stratum_core::codec_sv2::MessageFrame;
use stratum_core::common_messages_sv2::{SetupConnectionErrorOwned, SetupConnectionSuccessOwned};
use stratum_core::mining_sv2::{
    CloseChannelOwned, NewExtendedMiningJobOwned, OpenExtendedMiningChannelSuccessOwned,
    OpenMiningChannelErrorOwned, SetExtranoncePrefixOwned, SetNewPrevHashOwned, SetTargetOwned,
    SubmitSharesErrorOwned, SubmitSharesExtendedOwned, SubmitSharesSuccessOwned,
};
use stratum_core::parsers_sv2::{
    AnyMessage, AnyMessageOwned, CommonMessagesOwned, IsSv2Message, MiningOwned,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const CHANNEL: u32 = 7;
const PREFIX: [u8; 4] = [0xaa, 0xbb, 0xcc, 0xdd];
const EXTRANONCE_SIZE: u16 = 8;
const JOB_VERSION: u32 = 0x2000_0000;

async fn send<M: IsSv2Message + Serialize + GetSize>(w: &mut NoiseTcpWriteHalf, m: M) {
    let (ty, ext, ch) = (m.message_type(), m.extension_type(), m.channel_bit());
    w.write_frame(MessageFrame::from_message(m, ty, ext, ch).unwrap())
        .await
        .unwrap();
}

async fn recv(r: &mut NoiseTcpReadHalf) -> AnyMessageOwned {
    let mut f = r.read_frame().await.unwrap();
    let h = f.header();
    AnyMessage::try_from((h, f.payload())).unwrap().into_owned()
}

fn keys() -> (Secp256k1PublicKey, Secp256k1SecretKey) {
    let secp = secp256k1::Secp256k1::new();
    let sk = secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap();
    let kp = secp256k1::Keypair::from_secret_key(&secp, &sk);
    let (xonly, _) = kp.x_only_public_key();
    (Secp256k1PublicKey(xonly), Secp256k1SecretKey(sk))
}

/// A plausible non-segwit coinbase split around a 12-byte extranonce
/// (4-byte prefix + 8 bytes the miner rolls).
fn coinbase() -> (Vec<u8>, Vec<u8>) {
    let mut prefix = hex::decode("01000000").unwrap(); // version
    prefix.push(1); // one input
    prefix.extend([0u8; 32]); // null outpoint
    prefix.extend([0xff; 4]);
    prefix.push(4 + 12); // script: BIP34 height + extranonce
    prefix.extend([0x03, 0x01, 0x02, 0x03]);
    let mut suffix = vec![0xff; 4]; // sequence
    suffix.push(1); // one output
    suffix.extend(hex::decode("00f2052a01000000").unwrap());
    suffix.push(0x19);
    suffix.extend(hex::decode("76a914").unwrap());
    suffix.extend([0x22; 20]);
    suffix.extend(hex::decode("88ac").unwrap());
    suffix.extend([0u8; 4]); // locktime
    (prefix, suffix)
}

/// What the mock pool saw.
#[derive(Debug)]
enum Seen {
    User(String),
    Share(SubmitSharesExtendedOwned),
}

/// Serve one connection; answer each share with the next of `results`
/// (true = accept in a batch ack, false = reject).
async fn mock_pool(listener: TcpListener, seen: mpsc::UnboundedSender<Seen>, results: Vec<bool>) {
    let (pk, sk) = keys();
    let (sock, _) = listener.accept().await.unwrap();
    let noise = accept_noise_connection(sock, pk, sk, 3600).await.unwrap();
    let (mut r, mut w) = noise.into_split();

    let AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(setup)) = recv(&mut r).await
    else {
        panic!("expected SetupConnection");
    };
    assert_eq!(setup.min_version, 2);
    send(
        &mut w,
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    )
    .await;

    let AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(open)) = recv(&mut r).await
    else {
        panic!("expected OpenExtendedMiningChannel");
    };
    seen.send(Seen::User(
        String::from_utf8(open.user_identity.as_bytes().to_vec()).unwrap(),
    ))
    .unwrap();
    assert!(open.min_extranonce_size >= 6);
    // Difficulty 1 target, little endian.
    let mut target = [0u8; 32];
    target[26] = 0xff;
    target[27] = 0xff;
    send(
        &mut w,
        MiningOwned::OpenExtendedMiningChannelSuccess(OpenExtendedMiningChannelSuccessOwned {
            request_id: open.request_id,
            channel_id: CHANNEL,
            target: U256Owned::from(target),
            extranonce_size: EXTRANONCE_SIZE,
            extranonce_prefix: B032Owned::new(PREFIX.to_vec()).unwrap(),
            group_channel_id: 0,
        }),
    )
    .await;

    let (prefix, suffix) = coinbase();
    send(
        &mut w,
        MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: CHANNEL,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: JOB_VERSION,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(Vec::new()).unwrap(),
            coinbase_tx_prefix: B064KOwned::new(prefix).unwrap(),
            coinbase_tx_suffix: B064KOwned::new(suffix).unwrap(),
        }),
    )
    .await;
    send(
        &mut w,
        MiningOwned::SetNewPrevHash(SetNewPrevHashOwned {
            channel_id: CHANNEL,
            job_id: 1,
            prev_hash: U256Owned::from([0x11u8; 32]),
            ntime_start: 0x6553_f100,
            nbits: 0x1d00_ffff,
        }),
    )
    .await;

    // First share: accepted in a batch ack. Second: rejected.
    for accept in results {
        // Skip anything else, e.g. `UpdateChannel` after a suggested difficulty.
        let s = loop {
            if let AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(s)) =
                recv(&mut r).await
            {
                break s;
            }
        };
        let seq = s.sequence_number;
        seen.send(Seen::Share(s)).unwrap();
        if accept {
            send(
                &mut w,
                MiningOwned::SubmitSharesSuccess(SubmitSharesSuccessOwned {
                    channel_id: CHANNEL,
                    last_sequence_number: seq,
                    new_submits_accepted_count: 1,
                    new_shares_sum: 1,
                }),
            )
            .await;
        } else {
            send(
                &mut w,
                MiningOwned::SubmitSharesError(SubmitSharesErrorOwned {
                    channel_id: CHANNEL,
                    sequence_number: seq,
                    error_code: Str0255Owned::new(b"difficulty-too-low".to_vec()).unwrap(),
                }),
            )
            .await;
        }
    }
    // Keep the connection open until the test is done.
    tokio::time::sleep(Duration::from_secs(5)).await;
}

async fn read_json<R: tokio::io::AsyncRead + Unpin>(r: &mut BufReader<R>) -> Value {
    let mut s = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut s))
        .await
        .expect("timed out waiting for the proxy")
        .unwrap();
    assert!(n > 0, "proxy closed the miner connection");
    serde_json::from_str(&s).unwrap()
}

#[tokio::test]
async fn sv1_miner_mines_on_sv2_pool_through_proxy() {
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pool_addr = pool.local_addr().unwrap();
    let (tx, mut seen) = mpsc::unbounded_channel();
    tokio::spawn(mock_pool(pool, tx, vec![true, false]));

    let (pk, _) = keys();
    let url = format!("stratum2+tcp://127.0.0.1:{}/{pk}", pool_addr.port());
    let upstream = normalize_upstream(&url).expect("SV2 URL normalizes");
    assert!(upstream.starts_with("sv2://"));

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = probe.local_addr().unwrap();
    drop(probe);
    let metrics = Arc::new(ProxyMetrics::default());
    let cfg = ListenerConfig {
        bind: proxy_addr,
        upstream,
    };
    tokio::spawn(run_listener(cfg, metrics));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let miner = TcpStream::connect(proxy_addr).await.unwrap();
    let (r, mut w) = miner.into_split();
    let mut br = BufReader::new(r);
    // Like a Bitaxe: configure, subscribe, authorize without waiting.
    w.write_all(concat!(
        r#"{"id":1,"method":"mining.configure","params":[["version-rolling"],{"version-rolling.mask":"ffffffff","version-rolling.min-bit-count":16}]}"#, "\n",
        r#"{"id":2,"method":"mining.subscribe","params":["bitaxe/2.0"]}"#, "\n",
        r#"{"id":3,"method":"mining.authorize","params":["bc1qredeemer.rig1","x"]}"#, "\n",
    ).as_bytes())
    .await
    .unwrap();

    let configure = read_json(&mut br).await;
    assert_eq!(configure["id"], 1);
    assert_eq!(configure["result"]["version-rolling.mask"], "1fffe000");

    let subscribe = read_json(&mut br).await;
    assert_eq!(subscribe["id"], 2, "{subscribe}");
    assert_eq!(subscribe["result"][1], "aabbccdd");
    assert_eq!(subscribe["result"][2], EXTRANONCE_SIZE);

    let authorize = read_json(&mut br).await;
    assert_eq!(authorize["id"], 3);
    assert_eq!(authorize["result"], true);

    let diff = read_json(&mut br).await;
    assert_eq!(diff["method"], "mining.set_difficulty");
    assert!(
        (diff["params"][0].as_f64().unwrap() - 1.0).abs() < 1e-6,
        "{diff}"
    );

    let notify = read_json(&mut br).await;
    assert_eq!(notify["method"], "mining.notify", "{notify}");
    let p = &notify["params"];
    assert_eq!(p[0], "1");
    assert_eq!(p[5], "20000000");
    assert_eq!(p[6], "1d00ffff");
    assert_eq!(p[7], "6553f100");
    assert_eq!(p[8], true);
    assert_eq!(p[2], hex::encode(coinbase().0));

    match seen.recv().await.unwrap() {
        Seen::User(u) => assert_eq!(u, "bc1qredeemer.rig1"),
        other => panic!("expected the channel's user, got {other:?}"),
    }

    // Accepted share, with version rolling.
    w.write_all(
        b"{\"id\":4,\"method\":\"mining.submit\",\"params\":[\"bc1qredeemer.rig1\",\"1\",\"0102030405060708\",\"6553f101\",\"deadbeef\",\"00002000\"]}\n",
    )
    .await
    .unwrap();
    let ok = read_json(&mut br).await;
    assert_eq!(ok["id"], 4);
    assert_eq!(ok["result"], true, "{ok}");
    match seen.recv().await.unwrap() {
        Seen::Share(s) => {
            assert_eq!(s.channel_id, CHANNEL);
            assert_eq!(s.job_id, 1);
            assert_eq!(s.nonce, 0xdead_beef);
            assert_eq!(s.ntime, 0x6553_f101);
            assert_eq!(s.version, JOB_VERSION | 0x2000);
            assert_eq!(s.extranonce.as_bytes(), [1, 2, 3, 4, 5, 6, 7, 8]);
        }
        other => panic!("expected a share, got {other:?}"),
    }

    // Rejected share.
    w.write_all(
        b"{\"id\":5,\"method\":\"mining.submit\",\"params\":[\"bc1qredeemer.rig1\",\"1\",\"0102030405060709\",\"6553f101\",\"00000001\",\"00000000\"]}\n",
    )
    .await
    .unwrap();
    let rejected = read_json(&mut br).await;
    assert_eq!(rejected["id"], 5);
    assert!(rejected["result"] != true, "{rejected}");
    assert_eq!(rejected["error"][1], "difficulty-too-low");
}

#[tokio::test]
async fn wrong_authority_key_fails_the_dial() {
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = pool.local_addr().unwrap().port();
    let (tx, _seen) = mpsc::unbounded_channel();
    tokio::spawn(mock_pool(pool, tx, vec![]));
    // Some other valid key: the pool's certificate won't verify.
    let other = Secp256k1PublicKey::from_str("9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72")
        .unwrap();
    let upstream = normalize_upstream(&format!("stratum2+tcp://127.0.0.1:{port}/{other}")).unwrap();
    let res = hashu_proxy::upstream::dial(&upstream).await;
    assert!(res.is_err(), "dial must fail with the wrong authority key");
}

/// An SV1 pool for idle hashrate: answers the handshake, sends one job,
/// accepts every share.
async fn sv1_default_pool() -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (sock, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let id = v["id"].clone();
                    let out = match v["method"].as_str().unwrap_or_default() {
                        "mining.configure" => vec![
                            serde_json::json!({"id": id, "result": {"version-rolling": true, "version-rolling.mask": "1fffe000"}, "error": null}),
                        ],
                        "mining.subscribe" => vec![
                            serde_json::json!({"id": id, "result": [[["mining.notify", "s"]], "d0d0d0d0", 8], "error": null}),
                        ],
                        "mining.authorize" => vec![
                            serde_json::json!({"id": id, "result": true, "error": null}),
                            serde_json::json!({"id": null, "method": "mining.set_difficulty", "params": [1.0]}),
                            serde_json::json!({"id": null, "method": "mining.notify", "params": ["dj1", "11".repeat(32), "01aa", "02bb", [], "20000000", "1d00ffff", "60000000", false]}),
                        ],
                        "mining.submit" => {
                            vec![serde_json::json!({"id": id, "result": true, "error": null})]
                        }
                        _ => vec![],
                    };
                    for o in out {
                        if w.write_all(format!("{o}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn redemption_switches_live_miner_to_sv2_pool() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = pool.local_addr().unwrap().port();
    tokio::spawn(mock_pool(pool, tx, vec![true]));
    let (pk, _) = keys();

    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(sv1_default_pool().await, ledger.clone())
            // Test pools run on loopback.
            .with_private_pools(true),
    );
    let credit = CreditContext::new(Arc::new(ShareCrediter::new(ledger.clone())), router.clone());
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = probe.local_addr().unwrap();
    drop(probe);
    tokio::spawn(run_routed_listener(
        proxy,
        router,
        Arc::new(ProxyMetrics::default()),
        Some(credit),
        Duration::from_millis(20),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let miner = TcpStream::connect(proxy).await.unwrap();
    let (r, mut w) = miner.into_split();
    let mut br = BufReader::new(r);
    w.write_all(concat!(
        r#"{"id":1,"method":"mining.configure","params":[["version-rolling"],{"version-rolling.mask":"1fffe000"}]}"#, "\n",
        r#"{"id":2,"method":"mining.subscribe","params":["bitaxe/2.0"]}"#, "\n",
        r#"{"id":3,"method":"mining.authorize","params":["miner.1","x"]}"#, "\n",
    ).as_bytes())
    .await
    .unwrap();
    // The miner's extranonce, owned by the proxy.
    let (mut en1, mut en2_size) = (String::new(), 0);
    loop {
        let v = read_json(&mut br).await;
        if v["id"] == 2 {
            en1 = v["result"][1].as_str().unwrap().to_string();
            en2_size = v["result"][2].as_u64().unwrap() as usize;
        }
        if v["method"] == "mining.notify" {
            assert_eq!(v["params"][0], "dj1");
            break;
        }
    }
    assert_eq!((en1.len() / 2, en2_size), (2, 4));

    let id = RedemptionId::from_bytes([9; 16]);
    ledger
        .open(Redemption::new(
            id,
            3_274,
            format!("stratum2+tcp://127.0.0.1:{port}/{pk}"),
            "alice.rig".into(),
        ))
        .unwrap();

    // Same socket: the SV2 pool's job arrives, clean, with the SV2
    // prefix folded into coinb1.
    let notify = loop {
        let v = read_json(&mut br).await;
        if v["method"] == "mining.notify" && v["params"][0] == "1" {
            break v;
        }
    };
    assert_eq!(notify["params"][8], true);
    let coinb1 = notify["params"][2].as_str().unwrap();
    assert!(coinb1.ends_with("aabbccdd"), "{coinb1}");
    match seen.recv().await.unwrap() {
        Seen::User(u) => assert_eq!(u, "alice.rig"),
        other => panic!("{other:?}"),
    }

    w.write_all(
        b"{\"id\":10,\"method\":\"mining.submit\",\"params\":[\"miner.1\",\"1\",\"01020304\",\"6553f101\",\"deadbeef\",\"00002000\"]}\n",
    )
    .await
    .unwrap();
    let ok = loop {
        let v = read_json(&mut br).await;
        if v["id"] == 10 {
            break v;
        }
    };
    assert_eq!(ok["result"], true, "{ok}");
    match seen.recv().await.unwrap() {
        Seen::Share(s) => {
            // The pool sees the miner's extranonce mapped into its 8 bytes:
            // the proxy's 2, the miner's 4, then padding.
            let en = s.extranonce.as_bytes().to_vec();
            assert_eq!(en.len(), EXTRANONCE_SIZE as usize);
            assert_eq!(hex::encode(&en[..2]), en1);
            assert_eq!(en[2..6], [1, 2, 3, 4]);
            assert_eq!(s.version, JOB_VERSION | 0x2000);
        }
        other => panic!("{other:?}"),
    }
    // The accepted share was credited to the redemption.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if ledger.get(&id).unwrap().accumulated_hashes > 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "share not credited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Write SV1 lines to a dialed SV2 leg.
async fn sv1(w: &mut (impl tokio::io::AsyncWrite + Unpin), lines: &[Value]) {
    for l in lines {
        w.write_all(format!("{l}\n").as_bytes()).await.unwrap();
    }
}

/// Dial the pool on `pool_addr` straight through the translator, no proxy.
async fn dial_leg(
    port: u16,
) -> (
    BufReader<tokio::io::ReadHalf<hashu_proxy::upstream::PoolStream>>,
    tokio::io::WriteHalf<hashu_proxy::upstream::PoolStream>,
) {
    let (pk, _) = keys();
    let upstream = normalize_upstream(&format!("stratum2+tcp://127.0.0.1:{port}/{pk}")).unwrap();
    let leg = hashu_proxy::upstream::dial(&upstream).await.unwrap();
    let (r, w) = tokio::io::split(leg);
    (BufReader::new(r), w)
}

/// What the translator answers to SV1 requests it can't pass on: a
/// submit before authorize, an unknown method, a malformed or mismatched
/// submit, and repeats once the channel is open.
#[tokio::test]
async fn translator_answers_requests_it_cannot_forward() {
    use serde_json::json;
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = pool.local_addr().unwrap().port();
    let (tx, _seen) = mpsc::unbounded_channel();
    tokio::spawn(mock_pool(pool, tx, vec![]));
    let (mut r, mut w) = dial_leg(port).await;
    let submit = |id: u64, job: &str, en2: &str, version: Option<&str>| {
        let mut p = json!(["w", job, en2, "6553f101", "deadbeef"]);
        if let Some(v) = version {
            p.as_array_mut().unwrap().push(json!(v));
        }
        json!({"id": id, "method": "mining.submit", "params": p})
    };

    sv1(
        &mut w,
        &[
            json!("not an object"),
            json!({"id": null, "method": "mining.ping"}),
            submit(1, "1", "0102030405060708", None),
            json!({"id": 2, "method": "mining.ping", "params": []}),
            // No configure: version rolling stays off.
            json!({"id": 3, "method": "mining.subscribe", "params": ["x"]}),
            json!({"id": 4, "method": "mining.authorize", "params": ["w", "x,d=512"]}),
        ],
    )
    .await;
    let not_auth = read_json(&mut r).await;
    assert_eq!(
        (not_auth["id"].clone(), not_auth["error"][1].clone()),
        (json!(1), json!("not authorized"))
    );
    let ping = read_json(&mut r).await;
    assert_eq!(ping["id"], 2);
    assert!(
        ping["error"][1].as_str().unwrap().contains("not supported"),
        "{ping}"
    );
    let sub = read_json(&mut r).await;
    assert_eq!(sub["id"], 3);
    assert_eq!(sub["result"][1], "aabbccdd");
    assert_eq!(read_json(&mut r).await["id"], 4);
    assert_eq!(read_json(&mut r).await["method"], "mining.set_difficulty");
    assert_eq!(read_json(&mut r).await["method"], "mining.notify");

    sv1(
        &mut w,
        &[
            json!({"id": 5, "method": "mining.authorize", "params": ["w", "x"]}),
            json!({"id": 6, "method": "mining.subscribe", "params": ["x"]}),
            json!({"id": 7, "method": "mining.suggest_difficulty", "params": [1024]}),
            json!({"id": 8, "method": "mining.extranonce.subscribe", "params": []}),
            json!({"id": 9, "method": "mining.submit", "params": []}),
            submit(10, "99", "0102030405060708", None),
            submit(11, "1", "0102", None),
            submit(12, "1", "0102030405060708", Some("00002000")),
        ],
    )
    .await;
    let answers: Vec<Value> = [
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
        read_json(&mut r).await,
    ]
    .into();
    assert_eq!(
        answers[0]["result"], true,
        "authorize again: {}",
        answers[0]
    );
    assert_eq!(answers[1]["result"][1], "aabbccdd", "subscribe again");
    assert_eq!(answers[2]["result"], true);
    assert_eq!(answers[3]["result"], true);
    let errors: Vec<&str> = answers[4..]
        .iter()
        .map(|a| a["error"][1].as_str().unwrap())
        .collect();
    assert_eq!(
        errors,
        [
            "malformed mining.submit",
            "job not found",
            "extranonce2 is 2 bytes, want 8",
            "version rolling not allowed",
        ]
    );
}

/// How a scripted pool answers `OpenExtendedMiningChannel`.
enum Script {
    RefuseSetup,
    RefuseChannel,
    /// Open the channel, then send these.
    Open(Vec<MiningOwned>),
}

/// One connection: Noise, then `script`; then keep it open a while.
async fn scripted_pool(listener: TcpListener, script: Script) {
    let (pk, sk) = keys();
    let (sock, _) = listener.accept().await.unwrap();
    let noise = accept_noise_connection(sock, pk, sk, 3600).await.unwrap();
    let (mut r, mut w) = noise.into_split();
    let _setup = recv(&mut r).await;
    if let Script::RefuseSetup = script {
        send(
            &mut w,
            CommonMessagesOwned::SetupConnectionError(SetupConnectionErrorOwned {
                flags: 0,
                error_code: Str0255Owned::new(b"unsupported-protocol".to_vec()).unwrap(),
            }),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        return;
    }
    send(
        &mut w,
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    )
    .await;
    let AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(open)) = recv(&mut r).await
    else {
        panic!("expected OpenExtendedMiningChannel");
    };
    match script {
        Script::RefuseSetup => unreachable!(),
        Script::RefuseChannel => {
            send(
                &mut w,
                MiningOwned::OpenMiningChannelError(OpenMiningChannelErrorOwned {
                    request_id: open.request_id,
                    error_code: Str0255Owned::new(b"unknown-user".to_vec()).unwrap(),
                }),
            )
            .await
        }
        Script::Open(msgs) => {
            send(
                &mut w,
                MiningOwned::OpenExtendedMiningChannelSuccess(
                    OpenExtendedMiningChannelSuccessOwned {
                        request_id: open.request_id,
                        channel_id: CHANNEL,
                        target: U256Owned::from(target_for_difficulty_one()),
                        extranonce_size: EXTRANONCE_SIZE,
                        extranonce_prefix: B032Owned::new(PREFIX.to_vec()).unwrap(),
                        group_channel_id: 0,
                    },
                ),
            )
            .await;
            for m in msgs {
                send(&mut w, m).await;
            }
        }
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
}

/// Difficulty 1 target, little endian.
fn target_for_difficulty_one() -> [u8; 32] {
    let mut target = [0u8; 32];
    target[26] = 0xff;
    target[27] = 0xff;
    target
}

fn job(channel_id: u32, job_id: u32, ntime_start: Option<u32>) -> MiningOwned {
    let (prefix, suffix) = coinbase();
    MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
        channel_id,
        job_id,
        ntime_start: Sv2OptionOwned::new(ntime_start),
        version: JOB_VERSION,
        version_rolling_allowed: true,
        merkle_path: Seq0255Owned::new(Vec::new()).unwrap(),
        coinbase_tx_prefix: B064KOwned::new(prefix).unwrap(),
        coinbase_tx_suffix: B064KOwned::new(suffix).unwrap(),
    })
}

fn prev_hash(channel_id: u32, job_id: u32) -> MiningOwned {
    MiningOwned::SetNewPrevHash(SetNewPrevHashOwned {
        channel_id,
        job_id,
        prev_hash: U256Owned::from([0x11u8; 32]),
        ntime_start: 0x6553_f100,
        nbits: 0x1d00_ffff,
    })
}

async fn spawn_scripted(script: Script) -> u16 {
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = pool.local_addr().unwrap().port();
    tokio::spawn(scripted_pool(pool, script));
    port
}

#[tokio::test]
async fn refused_setup_fails_the_dial() {
    let port = spawn_scripted(Script::RefuseSetup).await;
    let (pk, _) = keys();
    let upstream = normalize_upstream(&format!("stratum2+tcp://127.0.0.1:{port}/{pk}")).unwrap();
    let err = hashu_proxy::upstream::dial(&upstream).await.err().unwrap();
    assert!(
        err.to_string()
            .contains("refused SetupConnection: unsupported-protocol"),
        "{err}"
    );
}

#[tokio::test]
async fn bad_sv2_upstreams_fail_the_dial() {
    let (pk, _) = keys();
    for (upstream, want) in [
        ("127.0.0.1:1".to_string(), "not an SV2 upstream"),
        ("sv2://127.0.0.1:1".to_string(), "no authority key"),
        (
            "sv2://127.0.0.1:1/notakey".to_string(),
            "bad SV2 authority key",
        ),
    ] {
        let err = hashu_proxy::sv2::dial(&upstream).await.err().unwrap();
        assert!(err.to_string().contains(want), "{upstream}: {err}");
    }
    // Nothing listening.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = dead.local_addr().unwrap().port();
    drop(dead);
    assert!(
        hashu_proxy::sv2::dial(&format!("sv2://127.0.0.1:{port}/{pk}"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn refused_channel_refuses_subscribe_and_authorize() {
    use serde_json::json;
    let port = spawn_scripted(Script::RefuseChannel).await;
    let (mut r, mut w) = dial_leg(port).await;
    sv1(
        &mut w,
        &[
            json!({"id": 1, "method": "mining.subscribe", "params": []}),
            json!({"id": 2, "method": "mining.authorize", "params": ["nobody", "x"]}),
        ],
    )
    .await;
    let sub = read_json(&mut r).await;
    assert_eq!(sub["id"], 1);
    assert!(
        sub["error"][1]
            .as_str()
            .unwrap()
            .contains("refused the channel: unknown-user"),
        "{sub}"
    );
    let auth = read_json(&mut r).await;
    assert_eq!(
        (auth["id"].clone(), auth["result"].clone()),
        (json!(2), json!(false))
    );
}

/// Pool messages after the channel opens: a new target, a new extranonce
/// prefix, jobs on the current tip, jobs for another channel (ignored),
/// and finally closing the channel, which ends the leg.
#[tokio::test]
async fn pool_messages_after_the_channel_reach_the_miner() {
    use serde_json::json;
    let mut harder = [0u8; 32];
    harder[25] = 0xff; // difficulty 256: difficulty one shifted down a byte
    harder[26] = 0xff;
    let port = spawn_scripted(Script::Open(vec![
        MiningOwned::SetTarget(SetTargetOwned {
            channel_id: CHANNEL,
            target: U256Owned::from(harder),
        }),
        MiningOwned::SetExtranoncePrefix(SetExtranoncePrefixOwned {
            channel_id: CHANNEL,
            extranonce_prefix: B032Owned::new(vec![1, 2, 3, 4]).unwrap(),
        }),
        // A job and tip for another channel: ignored.
        job(CHANNEL + 1, 5, None),
        prev_hash(CHANNEL + 1, 5),
        // Future job, then its tip: a clean notify.
        job(CHANNEL, 1, None),
        prev_hash(CHANNEL, 1),
        // A job on the current tip: notify, not clean.
        job(CHANNEL, 2, Some(0x6553_f100)),
        MiningOwned::CloseChannel(CloseChannelOwned {
            channel_id: CHANNEL,
            reason_code: Str0255Owned::new(b"maintenance".to_vec()).unwrap(),
        }),
    ]))
    .await;
    let (mut r, mut w) = dial_leg(port).await;
    sv1(
        &mut w,
        &[json!({"id": 1, "method": "mining.authorize", "params": ["w", "x"]})],
    )
    .await;
    assert_eq!(read_json(&mut r).await["result"], true);
    let d1 = read_json(&mut r).await;
    assert_eq!(d1["method"], "mining.set_difficulty");
    let d256 = read_json(&mut r).await;
    assert_eq!(d256["method"], "mining.set_difficulty");
    assert!(
        (d256["params"][0].as_f64().unwrap() - 256.0).abs() < 1.0,
        "{d256}"
    );
    let en = read_json(&mut r).await;
    assert_eq!(en["method"], "mining.set_extranonce");
    assert_eq!(en["params"], json!(["01020304", EXTRANONCE_SIZE]));
    let n1 = read_json(&mut r).await;
    assert_eq!(n1["method"], "mining.notify");
    assert_eq!(
        (n1["params"][0].clone(), n1["params"][8].clone()),
        (json!("1"), json!(true))
    );
    let n2 = read_json(&mut r).await;
    assert_eq!(
        (n2["params"][0].clone(), n2["params"][8].clone()),
        (json!("2"), json!(false))
    );
    // CloseChannel ends the leg.
    let mut rest = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut rest))
        .await
        .expect("leg should close")
        .unwrap_or(0);
    assert_eq!(n, 0, "unexpected {rest}");
}
