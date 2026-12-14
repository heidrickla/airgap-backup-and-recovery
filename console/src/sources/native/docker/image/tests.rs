use super::*;
use crate::testdir::TempDir;
use serde_json::json;
use std::io::Write;

const PREFIX: &[u8] = b"bundle prefix";
const SUFFIX: &[u8] = b"volume archive";
const LAYER: &[u8] = b"layer data, including com.docker.compose.project, must remain untouched";

fn append(tar: &mut tar::Builder<Vec<u8>>, name: &str, value: &[u8]) {
    let mut header = tar::Header::new_gnu();
    header.set_size(value.len() as u64);
    tar.append_data(&mut header, name, value).unwrap();
}

fn image_blob(tar: &mut tar::Builder<Vec<u8>>, bytes: &[u8]) -> Value {
    let id = format!("sha256:{}", checksum(bytes));
    append(tar, &blob(&id).unwrap(), bytes);
    json!({"digest":id,"size":bytes.len()})
}

struct Fixture {
    file: File,
    size: u64,
    manifest: String,
    config: String,
}

fn fixture(mutate: fn(&mut Value, &mut Value)) -> Fixture {
    let mut tar = tar::Builder::new(Vec::new());
    let layer = image_blob(&mut tar, LAYER);
    let config = image_blob(&mut tar, &serde_json::to_vec(&json!({
        "config":{"Labels":{"com.docker.compose.project":"source","com.docker.stack.namespace":"old","team":"blue"},"Env":["KEEP=1"]},
        "container_config":{"Labels":{"com.docker.swarm.service.name":"old","org.example":"ok"}}
    })).unwrap());
    let manifest = image_blob(
        &mut tar,
        &serde_json::to_vec(&json!({
            "config": config, "layers":[layer]
        }))
        .unwrap(),
    );
    let mut index = json!({"manifests":[manifest]});
    let mut legacy = json!([{"Config":blob(config["digest"].as_str().unwrap()).unwrap(),"RepoTags":null,"Layers":[blob(layer["digest"].as_str().unwrap()).unwrap()]}]);
    mutate(&mut index, &mut legacy);
    append(&mut tar, "index.json", &serde_json::to_vec(&index).unwrap());
    append(
        &mut tar,
        "manifest.json",
        &serde_json::to_vec(&legacy).unwrap(),
    );
    let bytes = tar.into_inner().unwrap();
    let tmp = TempDir::new("isolated-docker");
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .read(true)
        .open(tmp.0.join("private"))
        .unwrap();
    file.write_all(PREFIX).unwrap();
    file.write_all(&bytes).unwrap();
    file.write_all(SUFFIX).unwrap();
    file.seek(SeekFrom::Start(PREFIX.len() as u64)).unwrap();
    Fixture {
        file,
        size: bytes.len() as u64,
        manifest: manifest["digest"].as_str().unwrap().into(),
        config: config["digest"].as_str().unwrap().into(),
    }
}

#[test]
fn isolated_image_preserves_layers_bundle_boundaries_and_both_engine_id_formats() -> Res<()> {
    for by_manifest in [true, false] {
        let Fixture {
            mut file,
            size,
            manifest,
            config,
        } = fixture(|_, _| {});
        let expected = if by_manifest { &manifest } else { &config };
        let loaded = isolate(&mut file, size, expected)?;
        assert_ne!(&loaded, expected);
        assert_eq!(file.stream_position().unwrap(), PREFIX.len() as u64);
        let entries = members(&mut file, size)?;
        assert!(!entries.contains_key(&blob(&config)?));
        assert!(!entries.contains_key(&blob(&manifest)?));
        let index = entries["index.json"].read(&file, None)?;
        let legacy = entries["manifest.json"].read(&file, None)?;
        let top = &index["manifests"][0];
        let name = |item: &Value| blob(item["digest"].as_str().unwrap()).unwrap();
        let view = entries[&name(top)].read(&file, Some(top))?;
        let next = &view["config"];
        let doc = entries[&name(next)].read(&file, Some(next))?;
        assert_eq!(
            if by_manifest {
                &top["digest"]
            } else {
                &next["digest"]
            },
            &loaded
        );
        assert_eq!(legacy[0]["Config"], name(next));
        assert_eq!(
            doc["config"],
            json!({"Env":["KEEP=1"],"Labels":{"team":"blue"}})
        );
        assert_eq!(
            doc["container_config"]["Labels"],
            json!({"org.example":"ok"})
        );
        let layer_name = name(&view["layers"][0]);
        assert_eq!(legacy[0]["Layers"][0], layer_name);
        let layer = entries[&layer_name];
        let mut bytes = vec![0; layer.size as usize];
        file.read_exact_at(&mut bytes, layer.offset).unwrap();
        assert_eq!(bytes, LAYER);
        let mut before = [0; PREFIX.len()];
        file.read_exact_at(&mut before, 0).unwrap();
        assert_eq!(&before, PREFIX);
        file.seek(SeekFrom::Start(PREFIX.len() as u64 + size))
            .unwrap();
        let mut tail = vec![];
        file.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, SUFFIX);
    }
    Ok(())
}

#[test]
fn docker_image_slots_are_bounded_to_the_image_and_metadata_limit() -> Res<()> {
    let f = fixture(|_, _| {});
    let mut bytes = vec![b' '; METADATA_LIMIT as usize + 1];
    bytes[0..2].copy_from_slice(b"{}");
    f.file.write_all_at(&bytes, 0).unwrap();
    let slot = Member {
        offset: 0,
        size: METADATA_LIMIT,
    };
    assert_eq!(slot.read(&f.file, None)?, json!({}));
    let oversized = Member {
        size: METADATA_LIMIT + 1,
        ..slot
    };
    assert_eq!(oversized.read(&f.file, None).unwrap_err(), INVALID);
    let small = Member { size: 2, ..slot };
    assert!(
        small
            .write(&f.file, &json!({"too":"large"}), false)
            .is_err()
    );
    assert_eq!(small.read(&f.file, None)?, json!({}));

    let mut file = f.file;
    let mut tar = tar::Builder::new(Vec::new());
    append(&mut tar, "first", &[1; 512]);
    append(&mut tar, "first", b"y");
    let bytes = tar.into_inner().unwrap();
    file.write_all_at(&bytes, 0).unwrap();
    for (boundary, valid) in [(512, false), (1023, false), (1024, true), (2048, false)] {
        file.rewind().unwrap();
        assert_eq!(members(&mut file, boundary).is_ok(), valid, "{boundary}");
    }
    let mut many = tar::Builder::new(Vec::new());
    for n in 0..=4096 {
        append(&mut many, &n.to_string(), b"");
    }
    file.write_all_at(&many.into_inner().unwrap(), 0).unwrap();
    file.rewind().unwrap();
    assert_eq!(members(&mut file, 4096 * 512)?.len(), 4096);
    file.rewind().unwrap();
    assert!(members(&mut file, 4097 * 512).is_err());

    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_link_name("first").unwrap();
    link.set_path("second").unwrap();
    link.set_size(0);
    link.set_cksum();
    file.write_all_at(link.as_bytes(), 0).unwrap();
    file.rewind().unwrap();
    assert!(members(&mut file, 512).is_err());
    Ok(())
}

#[test]
fn unsafe_image_metadata_is_rejected_before_load() -> Res<()> {
    let cases: &[fn(&mut Value, &mut Value)] = &[
        |i, _| i["manifests"] = json!([]),
        |i, _| i["manifests"][0]["digest"] = json!("invalid"),
        |i, _| i["manifests"][0]["size"] = json!(14),
        |i, _| {
            i["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"] = json!("live")
        },
        |_, l| l[0]["Config"] = json!("elsewhere"),
        |_, l| l[0]["RepoTags"] = json!(["live:latest"]),
        |_, l| l.as_array_mut().unwrap().push(json!({})),
    ];
    for case in cases {
        let mut f = fixture(*case);
        assert!(isolate(&mut f.file, f.size, &f.manifest).is_err());
    }
    let mut f = fixture(|_, _| {});
    assert!(isolate(&mut f.file, f.size, &format!("sha256:{}", "1".repeat(64))).is_err());
    let entries = members(&mut f.file, f.size)?;
    let config = entries[&blob(&f.config)?];
    f.file.write_all_at(b"X", config.offset + 5).unwrap();
    assert!(
        isolate(&mut f.file, f.size, &f.manifest)
            .unwrap_err()
            .contains("verification")
    );
    let mut f = fixture(|_, _| {});
    assert!(isolate(&mut f.file, 512, &f.config).is_err());
    Ok(())
}
