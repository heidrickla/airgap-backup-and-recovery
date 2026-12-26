//! Recovery-side operations for a cleanroom. The origin is provenance only.
use super::*;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub(crate) struct NativePointId(pub(crate) String);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub(crate) replica_plan: String,
    pub(crate) snapshot: NativePointId,
    pub(crate) destination: String,
}

impl Selection {
    pub(crate) fn validate(&self) -> Res<()> {
        if !validate::id_ok(&self.replica_plan)
            || !validate::snapshot_ok(&self.snapshot.0)
            || !vmware::valid_destination(&self.destination)
        {
            return Err(
                "Select an enrolled replica plan, exact native point and new destination".into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub(crate) selection: Selection,
    pub(crate) point: Point,
    origin: Site,
    recovery: Site,
    original: Guest,
}

impl Pin {
    pub(crate) fn conflicts(&self, other: &Self) -> bool {
        self.recovery.same_instance(&other.recovery)
            && self
                .selection
                .destination
                .eq_ignore_ascii_case(&other.selection.destination)
    }

    pub(crate) fn receipt(&self) -> Value {
        json!({"source":self.origin.label,"source_instance":self.origin.instance,
            "recovery":self.recovery.label,"recovery_instance":self.recovery.instance,
            "node":self.recovery.node,"destination":self.selection.destination,"point":self.point})
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnedCopy {
    guest: Guest,
}

impl OwnedCopy {
    pub(crate) fn identity(&self) -> &str {
        &self.guest.uid
    }
}

pub(crate) struct Access<'a> {
    _lock: OperationLock,
    catalog: Catalog,
    profiles: Profiles,
    plans: BTreeMap<String, Plan>,
    log: &'a mut Log,
}

impl<'a> Access<'a> {
    pub(crate) fn open(log: &'a mut Log) -> Res<Self> {
        let lock = operation_lock()?;
        let plans = read_plans()?;
        let catalog = load(Path::new(CATALOG))?;
        let profiles = connections(&catalog)?;
        Ok(Self {
            _lock: lock,
            catalog,
            profiles,
            plans,
            log,
        })
    }

    pub(crate) fn pin(&mut self, selection: &Selection) -> Res<Pin> {
        selection.validate()?;
        let plan = self
            .plans
            .get(&selection.replica_plan)
            .ok_or("Enrolled replica plan is unavailable")?;
        if plan.active.side != Side::Origin
            || plan.pending.is_some()
            || plan.origin.same_instance(&plan.recovery)
            || !valid_destination(plan.recovery.platform, &selection.destination)
        {
            return Err("Choose an idle origin-to-recovery plan with a separate isolated site and valid slot".into());
        }
        let (origin, recovery, original) = (
            plan.origin.clone(),
            plan.recovery.clone(),
            plan.active.guest.clone(),
        );
        let point = self.backend().exact(&selection.snapshot.0)?;
        if point.workload.lineage != lineage(&origin, &original) {
            return Err(
                "The native point belongs to a different original workload identity".into(),
            );
        }
        Ok(Pin {
            selection: selection.clone(),
            point,
            origin,
            recovery,
            original,
        })
    }

    fn check_pin(&mut self, pin: &Pin) -> Res<()> {
        if &self.pin(&pin.selection)? != pin {
            return Err("The selected native point, origin or recovery identity changed".into());
        }
        self.backend().verify_site(&pin.recovery, &pin.original)
    }

    pub(crate) fn dry_run(&mut self, pin: &Pin, owner: &str) -> Res<()> {
        self.check_pin(pin)?;
        let guest = new_guest(pin, owner);
        let provider = &mut self.backend();
        if provider.existing(&pin.recovery, &guest, owner)?.is_some() {
            return Err("The dry run requires an unused recovery slot".into());
        }
        let target = provider.target_for(&pin.recovery, &guest, None)?;
        if is_vmware(pin.recovery.platform) {
            native::with_verified_bundle(&pin.point, |bundle| {
                vmware_replica::check_import(
                    &target,
                    pin.recovery.replica_site()?,
                    &pin.point,
                    bundle,
                    &guest.vmid,
                )
            })
        } else {
            target.check_replica_import(&pin.point, owner)
        }
    }

    pub(crate) fn materialize(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<OwnedCopy> {
        self.check_pin(pin)?;
        let guest = new_guest(pin, owner);
        let provider = &mut self.backend();
        let imported = match provider.existing(&pin.recovery, &guest, owner)? {
            Some(owned) => owned,
            None => provider.import(&pin.recovery, &guest, &pin.point, owner)?,
        };
        owned(pin, guest, imported, boot)
    }

    pub(crate) fn find_owned(
        &mut self,
        pin: &Pin,
        owner: &str,
        boot: bool,
    ) -> Res<Option<OwnedCopy>> {
        let guest = new_guest(pin, owner);
        self.backend().verify_site(&pin.recovery, &guest)?;
        self.backend()
            .existing(&pin.recovery, &guest, owner)?
            .map(|imported| owned(pin, guest, imported, boot))
            .transpose()
    }

    pub(crate) fn observe(&mut self, pin: &Pin, copy: &OwnedCopy, boot: bool) -> Res<bool> {
        self.check_pin(pin)?;
        self.read_copy(pin, copy, boot).map(|state| state.running)
    }

    pub(crate) fn boot(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        self.check_pin(pin)?;
        self.read_copy(pin, copy, true)?;
        let state = self.backend().control(
            &pin.recovery,
            &copy.guest,
            Command::Drill {
                owner: copy.guest.owner()?,
            },
        )?;
        if !state.running || !state.isolated || state.fenced || state.identity != copy.guest.uid {
            return Err("Provider did not confirm the owned VM running in isolation".into());
        }
        Ok(())
    }

    pub(crate) fn stop(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        // A stale origin point must not prevent containment of an already owned copy.
        self.backend().verify_site(&pin.recovery, &copy.guest)?;
        let state = self.backend().control(
            &pin.recovery,
            &copy.guest,
            Command::Stop {
                owner: copy.guest.owner()?,
            },
        )?;
        if !passive(&state) || state.identity != copy.guest.uid {
            return Err("Provider did not confirm an owned stopped and isolated VM".into());
        }
        Ok(())
    }

    fn read_copy(&mut self, pin: &Pin, copy: &OwnedCopy, boot: bool) -> Res<State> {
        let command = if boot {
            Command::InspectDrill {
                owner: copy.guest.owner()?,
            }
        } else {
            copy.guest.inspect()
        };
        let state = self
            .backend()
            .control(&pin.recovery, &copy.guest, command)?;
        if !state.isolated || state.fenced || state.identity != copy.guest.uid {
            return Err("Recovery copy identity or isolation is no longer verifiable".into());
        }
        Ok(state)
    }

    fn backend(&mut self) -> Provider<'_> {
        Provider {
            catalog: &self.catalog,
            profiles: &self.profiles,
            log: self.log,
        }
    }
}

fn new_guest(pin: &Pin, owner: &str) -> Guest {
    Guest {
        vmid: pin.selection.destination.clone(),
        uid: pin.original.uid.clone(),
        owner: Some(owner.into()),
        vmware: None,
    }
}

fn owned(pin: &Pin, mut guest: Guest, imported: Materialized, boot: bool) -> Res<OwnedCopy> {
    if !passive(&imported.state)
        || imported
            .state
            .identity
            .eq_ignore_ascii_case(&pin.original.uid)
    {
        return Err("Recovery site did not prove a distinct, stopped and isolated copy".into());
    }
    if let Some(mut vmware) = imported.vmware {
        if vmware.same_mac(pin.original.pin()?) {
            return Err(
                "The recovered VMware copy shares the original guest's network identity".into(),
            );
        }
        vmware.drill = boot;
        guest.vmware = Some(vmware);
    } else if is_vmware(pin.recovery.platform) {
        return Err("VMware did not return its verified placement receipt".into());
    }
    guest.uid = imported.state.identity;
    Ok(OwnedCopy { guest })
}

#[cfg(test)]
pub(crate) fn fixture_pin(selection: &Selection) -> Pin {
    let site = |id: &str| Site {
        source: id.into(),
        instance: id.into(),
        node: id.into(),
        revision: "revision".into(),
        label: id.into(),
        platform: Platform::Proxmox,
        vmware: None,
    };
    let origin = site("synthetic-origin");
    let original = Guest {
        vmid: "100".into(),
        uid: "original".into(),
        owner: None,
        vmware: None,
    };
    let point = Point {
        snapshot: selection.snapshot.0.clone(),
        time: "2026-12-15T00:00:00Z".into(),
        bytes: 1024,
        workload: crate::native_point::Workload {
            lineage: lineage(&origin, &original),
            name: "Synthetic guest".into(),
            label: "synthetic".into(),
            consistency: None,
            coordinated_storage: None,
            origin: None,
            server: None,
        },
    };
    Pin {
        selection: selection.clone(),
        point,
        origin,
        recovery: site("synthetic-recovery"),
        original,
    }
}

#[cfg(test)]
pub(crate) fn fixture_copy(pin: &Pin, owner: &str) -> OwnedCopy {
    let mut guest = new_guest(pin, owner);
    guest.uid = format!("recovery-{}", pin.selection.destination);
    OwnedCopy { guest }
}
