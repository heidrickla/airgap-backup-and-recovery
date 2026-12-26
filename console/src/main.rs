//! Administrator dashboard, backup job dispatcher and restricted receivers.

#[path = "../../shared/workstation_progress.rs"]
mod workstation_progress;

mod act;
mod alertmail;
mod application;
mod approvals;
mod b2meta;
mod browse;
mod cleanroom;
mod cleanup;
#[path = "../../shared/cleanup.rs"]
mod cleanup_plan;
#[path = "../../shared/cli.rs"]
mod cli;
#[path = "../../shared/cloud.rs"]
mod cloud;
// Its operations take what they need from the shared parts as each one is finished.
#[allow(dead_code)]
mod connect;
#[path = "../../shared/copies.rs"]
mod copies;
#[path = "../../shared/credentials.rs"]
mod credentials;
mod destinations;
mod engine;
mod engine_act;
#[path = "../../shared/enrolled.rs"]
mod enrolled;
mod ha_history;
mod health;
mod inventory;
mod jobs;
mod maintenance;
mod measure;
mod media;
mod model;
#[path = "../../shared/native_point.rs"]
mod native_point;
#[path = "../../shared/oci_restore.rs"]
mod oci_restore;
#[path = "../../shared/openstack_volume.rs"]
mod openstack_volume;
#[path = "../../shared/operation_lock.rs"]
mod operation_lock;
#[path = "../../shared/ovf.rs"]
mod ovf;
mod parse;
mod paths;
mod plan;
mod portable;
#[path = "../../shared/probe.rs"]
mod probe;
mod progress;
mod ratio;
mod reconcile;
#[path = "../../shared/reconnect.rs"]
mod reconnect;
mod recovery;
mod repo_setup;
mod reports;
#[path = "../../shared/repository.rs"]
mod repository;
mod serve;
mod site;
mod sources;
mod staged_vm;
mod staging;
mod sys;
#[cfg(test)]
mod testdir;
mod timefmt;
mod timers;
#[path = "../../shared/tools.rs"]
mod tools;
mod validate;
#[path = "../../shared/vmware_identity.rs"]
mod vmware_identity;
#[path = "../../shared/workspace.rs"]
mod workspace;
mod workstation_ops;

use std::process::ExitCode;

const USAGE: &str = "\
Console and inventory
airgap-console setup                       Set up HTTPS and administrator sign-in on this server
airgap-console setup --check               Check the installed Console without changing it
airgap-console setup --storage             Prepare a new, mounted local backup disk
airgap-console setup --reset-password      Change the local administrator password
airgap-console serve
airgap-console overview                    Print the dashboard data as JSON
airgap-console inventory [--test-alert] [--alert-state PATH]
airgap-console inventory-probe CONNECTION
airgap-console b2-metrics
airgap-console cleanroom list
airgap-console cleanroom show PLAN

Jobs and recovery points
airgap-console run-job JOB
airgap-console retry-job JOB
airgap-console retry-jobs
airgap-console cleanup-due
airgap-console copy-job JOB                Copy a job's new recovery points to its destinations
airgap-console cleanup-facts
airgap-console archive-job ID
airgap-console import-forest ID
airgap-console register-export CONNECTION OBJECT CAPTURED_AT FILE

Portable configuration
airgap-console portable keygen KEY
airgap-console portable export ARCHIVE KEY [SOURCE_ROOT]
airgap-console portable preview ARCHIVE KEY
airgap-console portable prepare ARCHIVE KEY NEW_DIRECTORY

Service units and restricted receivers
airgap-console act REQUEST_ID
airgap-console askpass PROMPT              Started by ssh while a system is being connected
airgap-console guest-serve INSTANCE
airgap-console guest-stop INSTANCE
airgap-console backup-progress observe UNIT...
airgap-console backup-progress observe-rollup UNIT...
airgap-console backup-progress receive FILE
airgap-console workstation-request
airgap-console workstation-full-run INSTANCE /absolute/ENGINE [WRITER OPTIONS]
airgap-console native-request proxmox SPOOL [STORAGE [BRIDGE]] [--coordinated-storage]
airgap-console native-request docker SPOOL IMAGE_DIGEST
airgap-console native-thaw NODE VMID UID PID NAME    Local watchdog only";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    // ssh starts its askpass program with the prompt as the only argument.
    if let Some(status) = connect::askpass::requested(&args[1..]) {
        return status;
    }
    if let Some(status) = cli::information(&args[1..], USAGE) {
        return status;
    }
    match args.get(1).map(String::as_str) {
        Some("setup") => serve::setup::main(&args[2..]),
        Some("serve") if args.len() == 2 => serve::main(),
        Some("register-export") => sources::register_export(&args[2..]),
        Some("archive-job") if args.len() == 3 => destinations::run(&args[2]),
        Some("run-job") if args.len() == 3 => jobs::run(&args[2]),
        Some("retry-job") if args.len() == 3 => jobs::retry(&args[2]),
        Some("copy-job") if args.len() == 3 => jobs::copy(&args[2]),
        Some("retry-jobs") if args.len() == 2 => jobs::dispatch(),
        Some("import-forest") if args.len() == 3 => jobs::forest::import(&args[2]),
        Some("workstation-request") if args.len() == 2 => workstation_ops::receive(),
        Some("workstation-full-run") => workstation_ops::launch_full(&args[2..]),
        Some("native-request") => sources::native::receive(&args[2..]),
        Some("native-thaw") => sources::native::thaw(&args[2..]),
        Some("inventory-probe") if args.len() == 3 => match sources::probe(&args[2]) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Some("b2-metrics") if args.len() == 2 => b2meta::main(),
        Some("cleanup-due") if args.len() == 2 => cleanup::due(),
        Some("cleanup-facts") if args.len() == 2 => cleanup::tell_facts(),
        Some("inventory") => inventory::main(args.get(2..).unwrap_or(&[])),
        Some("backup-progress") => progress::command(&args[2..]),
        Some("portable") => portable::command(&args[2..]),
        Some("overview") if args.len() == 2 => serve::print_overview(),
        Some("cleanroom") => match cleanroom::command(&args[2..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        },
        Some("act") if args.len() == 3 => act::main(args.get(2)),
        Some("guest-serve") if args.len() == 3 => engine_act::guest_serve(args.get(2)),
        Some("guest-stop") if args.len() == 3 => engine_act::guest_stop(args.get(2)),
        _ => {
            eprintln!("Run airgap-console --help for command syntax");
            ExitCode::from(2)
        }
    }
}
