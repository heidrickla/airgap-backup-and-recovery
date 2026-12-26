//! What the packaged units of the Console promise about a login typed in the browser.
#[test]
fn a_process_that_holds_a_typed_login_leaves_no_core_file() {
    let units = concat!(env!("CARGO_MANIFEST_DIR"), "/../etc/systemd/system");
    for unit in [
        "airgap-console.service",
        "airgap-act@.service",
        "airgap-cleanup.service",
    ] {
        let text = std::fs::read_to_string(format!("{units}/{unit}")).unwrap();
        let service = text.split("[Service]").nth(1).unwrap();
        let service = service.split("\n[").next().unwrap();
        let limits: Vec<_> = service
            .lines()
            .filter(|line| line.starts_with("LimitCORE="))
            .collect();
        assert_eq!(limits, ["LimitCORE=0"], "{unit}");
    }
}
