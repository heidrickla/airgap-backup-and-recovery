use super::*;
use crate::sources::{Object, Profile, Source, native};
use serde_json::{Value, json};
use std::io::Cursor;

const HOST: &str = "44f10000-e74b-4c68-95c8-8bc223a123c9";
const VM: &str = "4dd40000-5b70-4cb4-affe-03e4a9bda3ce";
const CONFIG: &str = "Virtual Machines/4dd40000-5b70-4cb4-affe-03e4a9bda3ce.vmcx";
const DISKS: &[&str] = &[
    "Virtual Hard Disks/OS.avhdx",
    "Virtual Hard Disks/Data.vhdx",
];

fn manifest() -> Value {
    json!({ "version":1,"host":HOST,"vm":VM,"configuration":CONFIG,"disks":DISKS,"files":[
        {"path":CONFIG,"bytes":4},{"path":DISKS[0],"bytes":4},{"path":DISKS[1],"bytes":4},
        {"path":"Virtual Hard Disks/Base.vhdx","bytes":4},{"path":"Snapshots/point.vmcx","bytes":4}
    ] })
}

fn stream(manifest: &Value) -> Vec<u8> {
    let mut data = serde_json::to_vec(manifest).unwrap();
    data.push(b'\n');
    for n in 0..manifest["files"].as_array().unwrap().len() {
        let file = [n as u8; 4];
        data.extend_from_slice(&file);
        data.extend_from_slice(ring::digest::digest(&ring::digest::SHA256, &file).as_ref());
    }
    data
}

fn subject() -> Subject {
    Subject {
        instance: Some(HOST.into()),
        object: VM.into(),
        identity: VM.into(),
        node: None,
    }
}

#[test]
fn binary_stream_requires_every_config_and_disk_byte_and_exact_eof() {
    if let Some(path) = std::env::var_os("AIRGAP_HYPERV_TEST_BUNDLE") {
        verify_file(Path::new(&path), &subject())
            .expect("receiver output must match the Rust wire contract");
    }
    let bytes = stream(&manifest());
    assert!(verify(&mut Cursor::new(&bytes), &subject()).is_ok());
    for size in [0, 12, bytes.len() - 31, bytes.len() - 1] {
        assert!(verify(&mut Cursor::new(&bytes[..size]), &subject()).is_err());
    }
    let mut corrupt = bytes.clone();
    let first_disk_digest = bytes.iter().position(|v| *v == b'\n').unwrap() + 1 + 36 + 4;
    corrupt[first_disk_digest] ^= 1;
    assert!(
        verify(&mut Cursor::new(corrupt), &subject())
            .unwrap_err()
            .contains("verification")
    );
    let mut tail = bytes;
    tail.push(0);
    assert!(verify(&mut Cursor::new(tail), &subject()).is_err());
}

#[test]
fn rejects_wrong_identity_missing_disks_and_windows_path_aliases() {
    for (key, value) in [
        ("host", json!(VM)),
        ("vm", json!(HOST)),
        ("configuration", json!("Virtual Machines/other.vmcx")),
    ] {
        let mut altered = manifest();
        altered[key] = value;
        assert!(verify(&mut Cursor::new(stream(&altered)), &subject()).is_err());
    }
    let mut missing = manifest();
    missing["files"].as_array_mut().unwrap().remove(2);
    assert!(verify(&mut Cursor::new(stream(&missing)), &subject()).is_err());
    for path in [
        "Virtual Hard Disks/os.AVHDX",
        "Virtual Machines/../../spill",
        "Snapshots/R:stream",
        "Snapshots/COM¹.txt",
        "Snapshots/AUX.vmcx",
        "Snapshots/leaf.",
        "Snapshots/leaf ",
        "Snapshots/leaf\\file",
        "outside/leaf",
        "Snapshots/point.vmcx/child",
    ] {
        let mut altered = manifest();
        altered["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path":path,"bytes":4}));
        assert!(
            verify(&mut Cursor::new(stream(&altered)), &subject()).is_err(),
            "{path}"
        );
    }
}

fn profile(native_json: Value) -> Profile {
    serde_json::from_value(json!({
        "platform":"hyperv","address":"hv.example.test","ssh":"inventory-lab","native":native_json
    }))
    .unwrap()
}

#[test]
fn native_capability_requires_typed_settings_and_pins_both_ids() {
    let provisioned = profile(json!({"ssh":"recovery-lab","hyperv":{"restore":true}}));
    assert!(provisioned.check().is_ok());
    assert!(profile(json!({"ssh":"other"})).check().is_err());
    assert!(
        profile(json!({"ssh":"other","restore_node":"unsafe","hyperv":{}}))
            .check()
            .is_err()
    );
    let discovery_only = profile(Value::Null);
    assert!(discovery_only.check().is_ok());
    let mut source = Source::new("20261214T022320-a1b2c3", "lab", "Windows lab", &provisioned);
    let mut vm = Object {
        id: VM.into(),
        identity: Some(VM.into()),
        kind: "vm".into(),
        name: "TestVM".into(),
        ..Default::default()
    };
    assert!(Target::new(&source, &vm, &provisioned).is_none());
    source.instance = Some(HOST.into());
    assert!(Target::new(&source, &vm, &discovery_only).is_none());
    let target = Target::new(&source, &vm, &provisioned).unwrap();
    assert_eq!(
        native::restore_label(&target).as_deref(),
        Some("Windows lab")
    );
    assert_eq!(connection(&target).unwrap().0, "recovery-lab");
    assert_eq!(
        connection(&target).unwrap().1.instance.as_deref(),
        Some(HOST)
    );
    let capture_only = profile(json!({"ssh":"recovery-lab","hyperv":{}}));
    let target = Target::new(&source, &vm, &capture_only).unwrap();
    assert!(native::restore_label(&target).is_none());
    vm.identity = Some(HOST.into());
    assert!(Target::new(&source, &vm, &provisioned).is_none());
    assert!(valid_destination("test-copy", "TestVM"));
    assert!(!valid_destination("TESTVM", "TestVM"));
    assert!(!valid_destination(&"A".repeat(65), "TestVM"));
}

#[test]
fn hyperv_native_inventory_rejects_blank_host_and_normalizes_guids() {
    let input = |host: String| {
        json!({"Instance":host,"Machines":[
            {"Id":VM.to_ascii_uppercase(),"Name":"TestVM","State":"Running","ProcessorCount":4}
        ]})
    };
    let scan = crate::sources::platforms::hyperv_with_identity(|command| {
        assert!(command.contains("Win32_ComputerSystemProduct"));
        assert!(command.contains("Machines=@(Get-VM | Select-Object "));
        Ok(input(HOST.to_ascii_uppercase()).to_string())
    })
    .unwrap();
    assert_eq!(scan.instance.as_deref(), Some(HOST));
    assert_eq!(scan.objects[0].identity.as_deref(), Some(VM));
    assert!(
        crate::sources::platforms::hyperv_with_identity(|_| Ok(input(
            "00000000-0000-0000-0000-000000000000".into()
        )
        .to_string()))
        .is_err()
    );
}
