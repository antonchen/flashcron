#[path = "integration_tests/core.rs"]
mod core;
#[cfg(feature = "dep-manager")]
#[path = "integration_tests/packages.rs"]
mod packages;
#[cfg(feature = "web")]
#[path = "integration_tests/web.rs"]
mod web;

#[cfg(feature = "web")]
async fn seed_web_job(db_path: &std::path::Path, name: &str, definition: serde_json::Value) {
    let db = flashcron::db::DatabaseManager::init(db_path.to_str().unwrap())
        .await
        .unwrap();
    let job = serde_json::from_value(definition).unwrap();
    assert!(db.store_job(name.to_owned(), job, false).await.unwrap());
}

#[cfg(feature = "web")]
static IPC_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(feature = "web")]
struct TestDaemon(std::process::Child);

#[cfg(feature = "web")]
impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_for_daemon_ready(config_path: &std::path::Path) {
    use flashcron::ipc::{IpcRequest, IpcResponse};
    use std::time::Duration;

    let mut ready = false;
    for _ in 0..50 {
        match flashcron::ipc::send_request_with_config(config_path, &IpcRequest::Status).await {
            Ok(IpcResponse::Status(_)) => {
                ready = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    assert!(ready, "daemon did not become ready");
}
