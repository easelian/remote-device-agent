//! Exercise the production pairing and connection loop with a disposable local
//! Router. This entry point is excluded from the distributed CLI.
use rdh_agent::{app, binding::Options};
use std::collections::BTreeMap;

#[tokio::main(worker_threads = 2)]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .expect("local port")
        .parse()
        .unwrap();
    let root = std::env::current_dir().unwrap();
    assert!(root.join("files").is_dir());
    let options = Options {
        server: format!("http://127.0.0.1:{port}"),
        config: root.join("rdh.json"),
        roots: BTreeMap::from([(
            "work".into(),
            root.join("files").to_str().unwrap().to_owned(),
        )]),
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    app::launch(options, rx, tx).await.unwrap();
}
