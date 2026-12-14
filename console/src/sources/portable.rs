use super::*;
use std::collections::BTreeSet;

pub(crate) fn validate_connections(value: &Value) -> Res<()> {
    let profiles: Profiles = serde_json::from_value(value.clone())
        .map_err(|_| "Unsupported inventory connection settings.")?;
    for (id, profile) in profiles {
        if !key(&id) || id == "primary" || id.starts_with("report-") || id.starts_with("storage-") {
            return Err("Invalid or reserved inventory connection name.".into());
        }
        profile.check()?;
    }
    Ok(())
}

#[test]
fn restored_connections_cannot_shadow_provisioned_sources() {
    let connection =
        |name: &str| json!({(name): {"platform":"docker","address":"lab.example","ssh":"lab"}});
    validate_connections(&connection("lab-docker")).unwrap();
    for name in [
        "bad/name",
        "primary",
        "report-not-a-host",
        "storage-reserved",
    ] {
        assert!(validate_connections(&connection(name)).is_err(), "{name}");
    }
}

pub(crate) fn prepare(catalog: &mut Catalog) -> Res<usize> {
    let mut ids = BTreeSet::new();
    if catalog.sources.len() > MAX_SOURCES {
        return Err("The configuration contains too many inventory sources.".into());
    }
    for source in &mut catalog.sources {
        if !validate::id_ok(&source.id)
            || !ids.insert(source.id.clone())
            || !key(&source.connection)
            || !bounded(&source.label, 96)
            || !bounded(&source.address, 512)
        {
            return Err("Invalid saved inventory source.".into());
        }
        if let Some(target) = &source.storage {
            target.validate()?;
            if !target.profile().matches(source)
                || source.connection != format!("storage-{}", source.id)
            {
                return Err("Invalid saved storage source binding.".into());
            }
        }
        validate_objects(&mut source.objects)?;
        source.rule_inventory = None;
        source.scanned = 0;
        source.attempted = 0;
        source.error = None;
        for object in &mut source.objects {
            object.state = None;
        }
        for record in source.access.values_mut() {
            record.discard_evidence();
        }
    }
    Ok(catalog.sources.len())
}
