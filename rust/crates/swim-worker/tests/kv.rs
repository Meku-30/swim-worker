//! Redis の継ぎ目 (Kv)。本物の Redis が要るものは #[ignore] (SWIM_TEST_REDIS_* を渡したときだけ)
use std::path::PathBuf;

use swim_worker::kv::fake::FakeKv;
use swim_worker::kv::{Kv, KvError, KvErrorKind};

#[test]
fn embedded_ca_matches_python() {
    let py = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../swim_worker/certs.py")).unwrap();
    let pem = swim_worker::certs::REDIS_CA_PEM;
    assert!(pem.starts_with("-----BEGIN CERTIFICATE-----"));
    assert!(py.contains(pem.trim_end()), "certs.py の CA_CERT_PEM と同じであること");
}

#[tokio::test]
async fn fake_kv_basic_ops() {
    let kv = FakeKv::default();
    assert_eq!(kv.get("a").await.unwrap(), None);
    assert!(kv.set_nx_ex("hb", "tok", 60).await.unwrap());
    assert!(!kv.set_nx_ex("hb", "other", 60).await.unwrap(), "NX");
    assert_eq!(kv.get("hb").await.unwrap().as_deref(), Some("tok"));
    kv.setex("r", 3600, b"bytes").await.unwrap();
    assert_eq!(kv.get_bytes("r"), Some(b"bytes".to_vec()));
    assert_eq!(kv.ttl_of("r"), Some(3600));
    kv.push("tasks:w", "t1");
    assert_eq!(kv.blpop("tasks:w", 1.0).await.unwrap().as_deref(), Some("t1"));
    assert_eq!(kv.blpop("tasks:w", 0.01).await.unwrap(), None);
    kv.sadd("s", "m").await.unwrap();
    assert!(kv.sismember("s", "m").await.unwrap());
    assert_eq!(
        kv.sismember_many(&[("s".into(), "m".into()), ("s".into(), "x".into())]).await.unwrap(),
        vec![Some(true), Some(false)]
    );
    assert_eq!(kv.smembers("s").await.unwrap(), vec!["m".to_string()]);
    kv.hset("h", "f", "v").await.unwrap();
    assert_eq!(kv.hget("h", "f"), Some("v".into()));
    assert_eq!(kv.del("s").await.unwrap(), 1);
}

#[tokio::test]
async fn fake_kv_injects_errors() {
    let kv = FakeKv::default();
    kv.fail_next("get", KvError::new(KvErrorKind::Connection, "down"));
    assert_eq!(kv.get("a").await.unwrap_err().kind, KvErrorKind::Connection);
    assert!(kv.get("a").await.is_ok(), "1 回だけ");
}

#[test]
fn kv_error_kinds_from_redis_errors() {
    use redis::{ErrorKind, RedisError, ServerErrorKind};
    let k = |e: RedisError| KvError::from(e).kind;
    assert_eq!(k(RedisError::from(std::io::Error::other("x"))), KvErrorKind::Connection);
    assert_eq!(k(RedisError::from((ErrorKind::AuthenticationFailed, "auth"))), KvErrorKind::Auth);
    assert_eq!(k(RedisError::from((ErrorKind::Server(ServerErrorKind::NoPerm), "NOPERM"))), KvErrorKind::NoPerm);
    assert_eq!(k(RedisError::from((ErrorKind::Server(ServerErrorKind::ResponseError), "ERR"))), KvErrorKind::Other);
}

#[tokio::test]
#[ignore = "本物の Redis (TLS・ACL) が要る。SWIM_TEST_REDIS_HOST などを渡す"]
async fn real_redis_tls_acl() {
    let env = |k: &str| std::env::var(k).unwrap();
    let name = env("SWIM_TEST_WORKER");
    let cfg = swim_worker::kv::RedisConfig {
        host: env("SWIM_TEST_REDIS_HOST"),
        port: env("SWIM_TEST_REDIS_PORT").parse().unwrap(),
        username: std::env::var("SWIM_TEST_REDIS_USER").ok(),
        password: std::env::var("SWIM_TEST_REDIS_PASSWORD").ok(),
        ca_pem: std::fs::read(env("SWIM_TEST_REDIS_CA")).unwrap(),
        client_name: name.clone(),
        socket_timeout: std::time::Duration::from_secs(30),
    };
    let kv = swim_worker::kv::connect(cfg).unwrap();
    kv.del(&format!("heartbeat:{name}")).await.unwrap();
    assert!(kv.set_nx_ex(&format!("heartbeat:{name}"), "t", 5).await.unwrap());
    assert_eq!(kv.blpop(&format!("tasks:{name}"), 1.0).await.unwrap(), None);
    assert_eq!(kv.sismember_many(&[("workers:approved".into(), name.clone())]).await.unwrap().len(), 1);
}

/// 本物の接続の道筋 (TLS の設定を組み立てる) が panic しないこと。
/// 2026-11-08 の試運転で rustls の暗号の実装が選ばれておらず、起動直後に落ちた (単体テストは偽物の Kv だけだった)
#[tokio::test]
async fn real_connect_path_does_not_panic() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        // つないできたらすぐ切る (TLS の握手は失敗する)
        while let Ok((s, _)) = l.accept().await {
            drop(s);
        }
    });
    let cfg = swim_worker::kv::RedisConfig {
        host: "127.0.0.1".into(),
        port,
        username: Some("worker-x".into()),
        password: Some("x".into()),
        ca_pem: swim_worker::certs::REDIS_CA_PEM.as_bytes().to_vec(),
        client_name: "x".into(),
        socket_timeout: std::time::Duration::from_secs(2),
    };
    let kv = swim_worker::kv::connect(cfg).unwrap();
    let e = kv.ping().await.unwrap_err();
    assert!(e.is_connection() || e.kind == KvErrorKind::Other, "{e:?}");
}

/// TLS の ClientHello (平文) から key_share の拡張にある group の番号を順に取り出す
fn key_share_groups(hello: &[u8]) -> Vec<u16> {
    let u16at = |b: &[u8], i: usize| u16::from_be_bytes([b[i], b[i + 1]]) as usize;
    // record (5) → handshake の型 (1)・長さ (3) → 版 (2)・random (32)
    assert_eq!(hello[0], 0x16, "TLS の handshake の record であること");
    assert_eq!(hello[5], 0x01, "ClientHello であること");
    let mut i = 5 + 4 + 2 + 32;
    i += 1 + hello[i] as usize; // session id
    i += 2 + u16at(hello, i); // cipher suites
    i += 1 + hello[i] as usize; // compression
    let end = i + 2 + u16at(hello, i);
    i += 2;
    while i + 4 <= end {
        let (ty, len) = (u16at(hello, i), u16at(hello, i + 2));
        let body = &hello[i + 4..i + 4 + len];
        if ty == 0x0033 {
            let mut out = Vec::new();
            let mut j = 2;
            while j + 4 <= body.len() {
                out.push(u16at(body, j) as u16);
                j += 4 + u16at(body, j + 2);
            }
            return out;
        }
        i += 4 + len;
    }
    panic!("key_share の拡張がない");
}

/// Redis への TLS の鍵の交換が耐量子の X25519MLKEM768 (0x11EC) を先頭に出すこと。
/// 本物の接続の道筋 (kv::connect → redis → rustls) が送る ClientHello を受けて確かめる。
/// rustls の部品が ring に戻ると X25519 (0x001D) だけになり落ちる
#[tokio::test]
async fn redis_tls_offers_x25519mlkem768_first() {
    use tokio::io::AsyncReadExt;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let got = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = vec![0u8; 5];
        s.read_exact(&mut buf).await.unwrap();
        let len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
        buf.resize(5 + len, 0);
        s.read_exact(&mut buf[5..]).await.unwrap();
        buf
    });
    let cfg = swim_worker::kv::RedisConfig {
        host: "127.0.0.1".into(),
        port,
        username: Some("worker-x".into()),
        password: Some("x".into()),
        ca_pem: swim_worker::certs::REDIS_CA_PEM.as_bytes().to_vec(),
        client_name: "x".into(),
        socket_timeout: std::time::Duration::from_secs(2),
    };
    let kv = swim_worker::kv::connect(cfg).unwrap();
    // ping と受け取りを同時に待ち、全体に期限を付ける (届かなければ止まり続けずに落とす)
    let (ping, got) = tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(kv.ping(), got) })
        .await
        .expect("ClientHello が 5 秒で届かない");
    let hello = got.unwrap_or_else(|e| panic!("ClientHello を受け取れない ({e}, ping: {ping:?})"));
    let groups = key_share_groups(&hello);
    assert_eq!(groups.first(), Some(&0x11EC), "先頭が X25519MLKEM768 であること: {groups:04x?}");
    assert!(groups.contains(&0x001D), "ML-KEM を持たない相手のため X25519 も出すこと: {groups:04x?}");
    // プロセスの既定の部品も同じ順
    let p = rustls::crypto::CryptoProvider::get_default().expect("既定の部品が入っていること");
    let names: Vec<_> = p.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(names[..2], [rustls::NamedGroup::X25519MLKEM768, rustls::NamedGroup::X25519]);
}

/// 本物の Redis と TLS の手合わせだけをして、決まった鍵の交換の group を出す。
/// Worker と同じに既定の部品 (kv::install_tls_provider) と ClientConfig::builder() を使う。ログインはしない。
/// SWIM_TEST_REDIS_HOST・SWIM_TEST_REDIS_PORT (・SWIM_TEST_REDIS_CA) を渡す。相手の名前は出さない
#[test]
#[ignore = "本物の Redis が要る。SWIM_TEST_REDIS_HOST などを渡す"]
fn live_redis_tls_prints_kx_group() {
    use std::io::Write;
    swim_worker::kv::install_tls_provider();
    let host = std::env::var("SWIM_TEST_REDIS_HOST").unwrap();
    let port: u16 = std::env::var("SWIM_TEST_REDIS_PORT").unwrap().parse().unwrap();
    let ca = match std::env::var("SWIM_TEST_REDIS_CA") {
        Ok(p) => std::fs::read(p).unwrap(),
        Err(_) => swim_worker::certs::REDIS_CA_PEM.as_bytes().to_vec(),
    };
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::pem::PemObject::pem_slice_iter(&ca) {
        roots.add(c.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.clone()).unwrap();
    let conn = rustls::ClientConnection::new(std::sync::Arc::new(cfg), name).unwrap();
    let t = std::time::Duration::from_secs(10);
    // 名前が複数の住所に解決されるときは順に試す (IPv6 だけ届かない環境など)
    let mut errs = Vec::new();
    let sock = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
        .expect("名前を引けない")
        .find_map(|a| std::net::TcpStream::connect_timeout(&a, t).map_err(|e| errs.push(e.kind())).ok())
        .unwrap_or_else(|| panic!("つながらない (住所ごとの失敗: {errs:?})"));
    sock.set_read_timeout(Some(t)).unwrap();
    sock.set_write_timeout(Some(t)).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    tls.write_all(b"PING\r\n").expect("TLS の手合わせに失敗");
    let v = tls.conn.protocol_version().unwrap();
    let g = tls.conn.negotiated_key_exchange_group().unwrap().name();
    println!("redis tls: {v:?}, kx group: {g:?}");
    assert_eq!(g, rustls::NamedGroup::X25519MLKEM768);
}
