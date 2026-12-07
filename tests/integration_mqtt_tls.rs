//! MQTT over TLS against a real broker, for the MQTT consumer and the edge connector.
//!
//! The broker exposes three listeners:
//! - 1883: plaintext, used only by the test itself to publish/subscribe
//! - 8883: TLS, requires a client certificate signed by the test CA (mTLS)
//! - 8884: TLS, server authentication only
//!
//! Certificates live in tests/fixtures/mtls and are regenerated with generate.sh there.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ilert::ilert::ILert;
use rumqttc::{Client, MqttOptions, QoS};
use serde_json::json;
use tempfile::NamedTempFile;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::{ContainerAsync, GenericImage, ImageExt, runners::AsyncRunner};
use tokio::sync::Mutex;
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use ilagent::config::ILConfig;
use ilagent::consumers::mqtt::run_mqtt_job;
use ilagent::db::ILDatabase;
use ilagent::edge_connector::run_edge_connector_job;
use ilagent::{DaemonContext, EdgeConnectorProbeState, MqttProbeState};

const MTLS_PORT: u16 = 8883;
const SERVER_TLS_PORT: u16 = 8884;

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mtls")
        .join(name)
        .to_string_lossy()
        .to_string()
}

struct Broker {
    _container: ContainerAsync<GenericImage>,
    plain_port: u16,
    mtls_port: u16,
    server_tls_port: u16,
}

async fn start_tls_broker() -> Broker {
    let certs = "/mosquitto/config/certs";
    let tls =
        format!("cafile {certs}/ca.pem\ncertfile {certs}/server.pem\nkeyfile {certs}/server.key\n");
    let conf = format!(
        "per_listener_settings false\nallow_anonymous true\n\
         listener 1883 0.0.0.0\n\
         listener {MTLS_PORT} 0.0.0.0\n{tls}require_certificate true\n\
         listener {SERVER_TLS_PORT} 0.0.0.0\n{tls}require_certificate false\n"
    );
    let read = |name: &str| std::fs::read(fixture(name)).unwrap();

    let container = GenericImage::new("eclipse-mosquitto", "2")
        .with_exposed_port(1883.tcp())
        .with_exposed_port(MTLS_PORT.tcp())
        .with_exposed_port(SERVER_TLS_PORT.tcp())
        .with_wait_for(WaitFor::message_on_stderr("mosquitto version"))
        .with_copy_to("/mosquitto/config/mosquitto.conf", conf.into_bytes())
        .with_copy_to(format!("{certs}/ca.pem"), read("ca.pem"))
        .with_copy_to(format!("{certs}/server.pem"), read("server.pem"))
        .with_copy_to(format!("{certs}/server.key"), read("server.key"))
        .start()
        .await
        .expect("Failed to start mosquitto container — is Docker running?");

    Broker {
        plain_port: container.get_host_port_ipv4(1883).await.unwrap(),
        mtls_port: container.get_host_port_ipv4(MTLS_PORT).await.unwrap(),
        server_tls_port: container.get_host_port_ipv4(SERVER_TLS_PORT).await.unwrap(),
        _container: container,
    }
}

struct Tls<'a> {
    ca: &'a str,
    client: Option<(&'a str, &'a str)>,
}

fn apply_tls(config: &mut ILConfig, tls: &Tls) {
    config.mqtt_tls = true;
    config.mqtt_ca_path = Some(fixture(tls.ca));
    if let Some((cert, key)) = tls.client {
        config.mqtt_client_cert_path = Some(fixture(cert));
        config.mqtt_client_key_path = Some(fixture(key));
    }
}

fn consumer_ctx(port: u16, tls: &Tls, db_path: &str, ilert_client: ILert) -> Arc<DaemonContext> {
    let mut config = ILConfig::new();
    // the broker certificate is issued for localhost and 127.0.0.1, so hostname
    // verification is exercised as well
    config.mqtt_host = Some("localhost".to_string());
    config.mqtt_port = Some(port);
    config.mqtt_name = Some(format!("ilagent-tls-{}", uuid::Uuid::new_v4()));
    config.event_topic = Some("ilert/events".to_string());
    config.heartbeat_topic = Some("ilert/heartbeats".to_string());
    config.mqtt_qos = 1;
    config.db_file = db_path.to_string();
    apply_tls(&mut config, tls);

    let db = ILDatabase::new(db_path);
    db.prepare_database();

    Arc::new(DaemonContext {
        config,
        db: Mutex::new(db),
        ilert_client,
        running: AtomicBool::new(true),
        mqtt_probe: Some(MqttProbeState::new(2)),
        kafka_probe: None,
        edge_connector_probe: None,
        pull_probe: None,
    })
}

fn plain_publish(port: u16, topic: &str, payload: &str) {
    let mut opts = MqttOptions::new(
        format!("test-pub-{}", uuid::Uuid::new_v4()),
        "127.0.0.1",
        port,
    );
    opts.set_keep_alive(Duration::from_secs(5));
    let (client, mut connection) = Client::new(opts, 10);
    let conn = std::thread::spawn(move || {
        for notification in connection.iter() {
            if notification.is_err() {
                break;
            }
        }
    });
    client
        .publish(topic, QoS::AtLeastOnce, false, payload.as_bytes())
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let _ = client.disconnect();
    let _ = conn.join();
}

/// Stops the job when dropped, so a failing assertion ends the test instead of
/// leaving the blocking consumer running and the runtime waiting on it forever.
struct StopOnDrop(Arc<DaemonContext>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Relaxed);
    }
}

async fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    condition()
}

/// Runs the MQTT consumer against `port` with the given TLS material and
/// asserts that an event published on the broker reaches the ilert API.
async fn assert_consumer_delivers(port_of: fn(&Broker) -> u16, tls: Tls<'_>) {
    let broker = start_tls_broker().await;
    let api = MockServer::start().await;
    let summaries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = summaries.clone();
    Mock::given(method("POST"))
        .and(path_regex("/v1/events/mqtt/.*"))
        .respond_with(move |req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            seen.lock()
                .unwrap()
                .push(body["summary"].as_str().unwrap_or_default().to_string());
            ResponseTemplate::new(202)
        })
        .mount(&api)
        .await;

    let tmp = NamedTempFile::new().unwrap();
    let ilert_client = ILert::new_with_opts(Some(api.uri().as_str()), None, Some(5), None).unwrap();
    let ctx = consumer_ctx(
        port_of(&broker),
        &tls,
        tmp.path().to_str().unwrap(),
        ilert_client,
    );
    let _stop = StopOnDrop(ctx.clone());
    let job_ctx = ctx.clone();
    let _consumer = tokio::task::spawn_blocking(move || run_mqtt_job(job_ctx));

    let probe = ctx.mqtt_probe.as_ref().unwrap();
    let ready = wait_until(Duration::from_secs(15), || probe.is_ready()).await;
    assert!(
        ready,
        "consumer never subscribed over TLS, last error: {:?}",
        probe.last_error()
    );

    plain_publish(
        broker.plain_port,
        "ilert/events",
        r#"{"apiKey": "tls-key", "eventType": "ALERT", "summary": "over tls", "alertKey": "tls-1"}"#,
    );

    let delivered = wait_until(Duration::from_secs(10), || {
        !summaries.lock().unwrap().is_empty()
    })
    .await;
    assert!(delivered, "event was not forwarded to ilert");
    assert_eq!(summaries.lock().unwrap().as_slice(), ["over tls"]);
}

/// Runs the MQTT consumer and asserts it never establishes a session.
async fn assert_consumer_cannot_connect(port_of: fn(&Broker) -> u16, tls: Tls<'_>) -> String {
    let broker = start_tls_broker().await;
    let tmp = NamedTempFile::new().unwrap();
    let ctx = consumer_ctx(
        port_of(&broker),
        &tls,
        tmp.path().to_str().unwrap(),
        ILert::new().unwrap(),
    );
    let _stop = StopOnDrop(ctx.clone());
    let job_ctx = ctx.clone();
    let _consumer = tokio::task::spawn_blocking(move || run_mqtt_job(job_ctx));

    let probe = ctx.mqtt_probe.as_ref().unwrap();
    let errored = wait_until(Duration::from_secs(15), || probe.last_error().is_some()).await;
    // give a wrongly accepted handshake time to surface as a ConnAck
    tokio::time::sleep(Duration::from_secs(2)).await;

    assert!(errored, "expected a connection error");
    assert!(
        !probe.connected.load(Ordering::Relaxed),
        "consumer must not connect"
    );
    probe.last_error().unwrap()
}

// --- MQTT consumer ---

#[tokio::test]
async fn mqtt_consumer_mtls_with_pkcs8_client_key() {
    let tls = Tls {
        ca: "ca.pem",
        client: Some(("client-pkcs8.pem", "client-pkcs8.key")),
    };
    assert_consumer_delivers(|b| b.mtls_port, tls).await;
}

#[tokio::test]
async fn mqtt_consumer_mtls_with_rsa_pkcs1_client_key() {
    let tls = Tls {
        ca: "ca.pem",
        client: Some(("client-rsa.pem", "client-rsa.key")),
    };
    assert_consumer_delivers(|b| b.mtls_port, tls).await;
}

#[tokio::test]
async fn mqtt_consumer_mtls_with_ec_sec1_client_key() {
    let tls = Tls {
        ca: "ca.pem",
        client: Some(("client-sec1.pem", "client-sec1.key")),
    };
    assert_consumer_delivers(|b| b.mtls_port, tls).await;
}

#[tokio::test]
async fn mqtt_consumer_server_tls_without_client_cert() {
    let tls = Tls {
        ca: "ca.pem",
        client: None,
    };
    assert_consumer_delivers(|b| b.server_tls_port, tls).await;
}

#[tokio::test]
async fn mqtt_consumer_rejected_by_mtls_broker_without_client_cert() {
    // proves the mTLS listener really enforces client certificates, so the
    // successful mTLS tests above actually exercise the client key
    let tls = Tls {
        ca: "ca.pem",
        client: None,
    };
    assert_consumer_cannot_connect(|b| b.mtls_port, tls).await;
}

#[tokio::test]
async fn mqtt_consumer_rejects_broker_from_unknown_ca() {
    let tls = Tls {
        ca: "other-ca.pem",
        client: None,
    };
    let err = assert_consumer_cannot_connect(|b| b.server_tls_port, tls).await;
    assert!(err.contains("UnknownIssuer"), "unexpected error: {}", err);
}

// --- edge connector, mqtt delivery mode ---

#[tokio::test]
async fn edge_connector_mqtt_delivery_over_mtls() {
    let topic = "edge/tls/test";
    let broker = start_tls_broker().await;

    let poll_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/edge-connections/events"))
        .and(query_param("after-id", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [{
            "id": 1,
            "payload": {
                "id": "77",
                "summary": "edge over tls",
                "eventType": "alert-created",
                "status": "PENDING",
                "timestamp": "2026-05-04T10:00:00.000Z"
            }
        }]})))
        .up_to_n_times(1)
        .mount(&poll_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/edge-connections/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [] })))
        .mount(&poll_server)
        .await;

    // verify on the plaintext listener, so only ilagent's side uses TLS
    let sub_opts = MqttOptions::new(
        format!("verify-{}", uuid::Uuid::new_v4()),
        "127.0.0.1",
        broker.plain_port,
    );
    let (sub_client, mut sub_loop) = rumqttc::AsyncClient::new(sub_opts, 100);
    sub_client.subscribe(topic, QoS::AtLeastOnce).await.unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let payloads = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let (count, store) = (received.clone(), payloads.clone());
    let sub = tokio::spawn(async move {
        while let Ok(event) = sub_loop.poll().await {
            if let rumqttc::Event::Incoming(rumqttc::Packet::Publish(p)) = event {
                store
                    .lock()
                    .await
                    .push(serde_json::from_slice(&p.payload).unwrap());
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut config = ILConfig::new();
    config.edge_connector_key = Some("iec1:mqtt-tls-test".to_string());
    config.edge_mode = Some("mqtt".to_string());
    config.edge_topic = Some(topic.to_string());
    config.edge_api_host = Some(poll_server.uri());
    config.edge_poll_interval = 1;
    config.mqtt_host = Some("localhost".to_string());
    config.mqtt_port = Some(broker.mtls_port);
    config.mqtt_name = Some(format!("edge-tls-{}", uuid::Uuid::new_v4()));
    config.mqtt_qos = 1;
    apply_tls(
        &mut config,
        &Tls {
            ca: "ca.pem",
            client: Some(("client-pkcs8.pem", "client-pkcs8.key")),
        },
    );
    let db_file = NamedTempFile::new().unwrap();
    config.db_file = db_file.path().to_string_lossy().to_string();

    let db = ILDatabase::new(config.db_file.as_str());
    db.prepare_database();
    let ctx = Arc::new(DaemonContext {
        config,
        db: Mutex::new(db),
        ilert_client: ILert::new().unwrap(),
        running: AtomicBool::new(true),
        mqtt_probe: None,
        kafka_probe: None,
        edge_connector_probe: Some(EdgeConnectorProbeState::new()),
        pull_probe: None,
    });

    let job_ctx = ctx.clone();
    let job = tokio::spawn(async move { run_edge_connector_job(job_ctx).await });

    let probe = ctx.edge_connector_probe.as_ref().unwrap();
    wait_until(Duration::from_secs(15), || {
        received.load(Ordering::SeqCst) >= 1
    })
    .await;
    ctx.running.store(false, Ordering::Relaxed);
    job.await.unwrap();
    sub_client.disconnect().await.ok();
    sub.abort();

    assert_eq!(
        probe.items_delivered.load(Ordering::Relaxed),
        1,
        "last error: {:?}",
        probe.last_error.lock().unwrap()
    );
    let msgs = payloads.lock().await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["id"], "77");
    assert_eq!(msgs[0]["summary"], "edge over tls");
}
