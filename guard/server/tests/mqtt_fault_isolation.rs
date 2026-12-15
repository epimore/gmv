#![cfg(all(unix, feature = "db-sqlite"))]

use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

use base::tokio::{self, io::AsyncReadExt, net::TcpStream, time};
use base_db::dbx::{
    DatabasePoolConfig,
    sqlitex::{SqliteConnectionConfig, build_sqlite_pool},
};
use gmv_guard_server::integration::model::{
    Integration, IntegrationTransport, MqttRuntimeApplyState, MqttRuntimeConfig,
    MqttRuntimeRevision,
};
use gmv_guard_server::store::{persistent::IntegrationRepository, sqlite::SqliteStore};
use gmv_protocol::common::v1::{NodeIdentity, NodeKind};
use gmv_protocol::guard::v1::{
    NodeResourceSnapshot, RegisterNodeRequest, guard_node_control_client::GuardNodeControlClient,
};

struct Process(Child);

impl Process {
    async fn wait(&mut self) -> ExitStatus {
        time::timeout(Duration::from_secs(9), async {
            loop {
                if let Some(result) = self.0.try_wait().unwrap() {
                    return result;
                }
                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn revision(port: u16) -> MqttRuntimeRevision {
    MqttRuntimeRevision {
        revision: 0,
        protocol_version: "v3".to_string(),
        broker: "127.0.0.1".to_string(),
        port,
        client_id: "guard-fault-isolation-test".to_string(),
        username: None,
        password_ciphertext: None,
        tls: false,
        publish_event_ttl_sec: 60,
        created_by: "test".to_string(),
        created_at_ms: 100,
    }
}

fn loopback() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

async fn wait_for_state(
    repository: &IntegrationRepository,
    matches: impl Fn(&MqttRuntimeConfig) -> bool,
) -> MqttRuntimeConfig {
    time::timeout(Duration::from_secs(18), async {
        loop {
            if let Some(config) = repository.mqtt_runtime_config().await.unwrap()
                && matches(&config)
            {
                return config;
            }
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("MQTT runtime did not reach the expected state")
}

async fn assert_guard_serving(http: SocketAddr, grpc: SocketAddr, node: &str, connected: bool) {
    let origin = format!("http://{http}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let login = client
        .post(format!("{origin}/api/v2/auth/login"))
        .header("origin", &origin)
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"test-bootstrap-password"}"#)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let status = client
        .get(format!(
            "{origin}/api/v2/integrations/business/mqtt/runtime"
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let status: base::serde_json::Value = base::serde_json::from_str(&status).unwrap();
    assert_eq!(status["broker_connected"].as_bool(), Some(connected));
    time::timeout(Duration::from_secs(3), async {
        let mut rpc = GuardNodeControlClient::connect(format!("http://{grpc}"))
            .await
            .unwrap();
        rpc.register_node(RegisterNodeRequest {
            identity: Some(NodeIdentity {
                node_id: node.to_string(),
                instance_id: node.to_string(),
                kind: NodeKind::Stream as i32,
            }),
            software_version: "test".to_string(),
            started_at_epoch_ms: 1,
            startup_snapshot: Some(NodeResourceSnapshot::default()),
            ..Default::default()
        })
        .await
        .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires local mosquitto on PATH"]
async fn optional_mqtt_failures_do_not_exit_guard() {
    let folder = std::env::temp_dir().join(format!("guard-mqtt-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&folder).unwrap();
    let database = folder.join("guard.db");
    let pool = build_sqlite_pool(
        SqliteConnectionConfig::new(&database),
        DatabasePoolConfig::default(),
    )
    .unwrap();
    let store = SqliteStore::new(pool.clone());
    store.migrate().await.unwrap();
    let repository = IntegrationRepository::Sqlite(store);
    repository
        .upsert(&Integration {
            integration_id: "mqtt-fault-test".to_string(),
            name: "MQTT isolation".to_string(),
            transport: IntegrationTransport::Mqtt,
            inbound_enabled: false,
            outbound_enabled: true,
            enabled: true,
            scopes: vec!["streams:read".to_string()],
            expires_at_ms: None,
            config_version: 1,
            created_by: "test".to_string(),
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .unwrap();

    let stalled_broker = loopback();
    let stalled_address = stalled_broker.local_addr().unwrap();
    stalled_broker.set_nonblocking(true).unwrap();
    let stalled_broker = tokio::net::TcpListener::from_std(stalled_broker).unwrap();
    repository
        .save_mqtt_runtime_config(&revision(stalled_address.port()), 0)
        .await
        .unwrap();
    let broker_address = loopback().local_addr().unwrap();
    let _broker = Process(
        Command::new("mosquitto")
            .args(["-p", &broker_address.port().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start local mosquitto"),
    );

    let http = loopback().local_addr().unwrap();
    let grpc = loopback().local_addr().unwrap();
    let config_file = folder.join("guard.yml");
    fs::write(&config_file, format!(
        "log: {{ file: false }}\nguard:\n  http:\n    bind_addr: '{http}'\n    origins: ['http://{http}']\n    tls: {{ enabled: false }}\n  grpc:\n    bind_addr: '{grpc}'\n    tls: {{ enabled: false }}\n  database:\n    auto_migrate: false\n    sqlite: {{ path: '{}' }}\n  bootstrap:\n    admin: {{ username: admin, pass: test-bootstrap-password }}\n",
        database.display()
    )).unwrap();
    let logs = folder.join("guard.log");
    let log = File::create(&logs).unwrap();
    let mut guard = Process(
        Command::new(env!("CARGO_BIN_EXE_gmv-guard-server"))
            .arg("start")
            .arg("-c")
            .arg(&config_file)
            .current_dir(&folder)
            .stderr(log.try_clone().unwrap())
            .stdout(log)
            .spawn()
            .unwrap(),
    );

    let (mut first, _) = time::timeout(Duration::from_secs(8), stalled_broker.accept())
        .await
        .unwrap()
        .unwrap();
    wait_for_state(&repository, |config| {
        config.apply_state == MqttRuntimeApplyState::Degraded
    })
    .await;
    assert_guard_serving(http, grpc, "during-broker-fault", false).await;
    time::timeout(Duration::from_secs(2), first.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();

    repository
        .save_mqtt_runtime_config(&revision(stalled_address.port()), 1)
        .await
        .unwrap();
    let (mut superseded, _) = time::timeout(Duration::from_secs(4), stalled_broker.accept())
        .await
        .unwrap()
        .unwrap();
    repository
        .save_mqtt_runtime_config(&revision(broker_address.port()), 2)
        .await
        .unwrap();
    let connected = wait_for_state(&repository, |config| {
        config.desired_revision == 3 && config.apply_state == MqttRuntimeApplyState::Connected
    })
    .await;
    assert_eq!(connected.active_revision, Some(3));
    time::timeout(
        Duration::from_secs(2),
        superseded.read_to_end(&mut Vec::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_guard_serving(http, grpc, "after-revision-race", true).await;

    base_db::sqlx::query("ALTER TABLE guard_integration RENAME TO integration_test_fault")
        .execute(&pool)
        .await
        .unwrap();
    time::timeout(Duration::from_secs(4), async {
        while !fs::read_to_string(&logs)
            .unwrap()
            .contains("reason=reconcile_failed")
        {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_guard_serving(http, grpc, "during-mqtt-store-fault", false).await;
    base_db::sqlx::query("ALTER TABLE integration_test_fault RENAME TO guard_integration")
        .execute(&pool)
        .await
        .unwrap();
    wait_for_state(&repository, |config| {
        config.apply_state == MqttRuntimeApplyState::Connected
            && config.active_revision == Some(3)
            && config.last_transition_at_ms > connected.last_transition_at_ms
    })
    .await;
    assert_guard_serving(http, grpc, "after-mqtt-store-fault", true).await;
    assert!(guard.0.try_wait().unwrap().is_none());

    repository
        .save_mqtt_runtime_config(&revision(stalled_address.port()), 3)
        .await
        .unwrap();
    let (mut during_shutdown, _) = time::timeout(Duration::from_secs(4), stalled_broker.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-TERM", &guard.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(guard.wait().await.success());
    time::timeout(
        Duration::from_secs(2),
        during_shutdown.read_to_end(&mut Vec::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(TcpStream::connect(grpc).await.is_err());

    let _occupied = TcpListener::bind(http).unwrap();
    let mut blocked = Process(
        Command::new(env!("CARGO_BIN_EXE_gmv-guard-server"))
            .arg("start")
            .arg("-c")
            .arg(&config_file)
            .current_dir(&folder)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert_eq!(blocked.wait().await.code(), Some(1));
    pool.close().await;
    fs::remove_dir_all(folder).unwrap();
}
