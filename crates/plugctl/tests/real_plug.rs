//! Tests against a real plug. Skipped unless `PLUGCTL_TEST_PLUG` names one in the config;
//! switching needs `PLUGCTL_TEST_SWITCH=1` as well. See `docs/manual-tests.md`.

use plugctl::{Config, Controller, CycleOptions};

fn plug() -> Option<String> {
    std::env::var("PLUGCTL_TEST_PLUG").ok()
}

fn controller() -> Controller {
    let path = Config::default_path().expect("config path");
    Controller::new(Config::load(&path).expect("config"))
}

#[tokio::test]
async fn reads_state() {
    let Some(name) = plug() else {
        eprintln!("PLUGCTL_TEST_PLUG not set; skipping");
        return;
    };
    let p = controller().connect(&name, None).await.expect("connect");
    let expected = p.config.as_ref().expect("plug is configured").mac;
    assert_eq!(p.info.mac, expected);
}

#[tokio::test]
async fn cycles() {
    let (Some(name), Ok("1")) = (plug(), std::env::var("PLUGCTL_TEST_SWITCH").as_deref()) else {
        eprintln!("PLUGCTL_TEST_PLUG and PLUGCTL_TEST_SWITCH=1 not both set; skipping");
        return;
    };
    let mut p = controller().connect(&name, None).await.expect("connect");
    p.cycle(CycleOptions::default()).await.expect("cycle");
    assert!(p.info.on);
}
