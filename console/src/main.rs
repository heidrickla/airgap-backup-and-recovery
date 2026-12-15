//! Airgap Console: the administrator dashboard for the backup and recovery jobs on the backups VM.
//!
//!   airgap-console serve        HTTPS, sign-in, the page and the API (user airgap)
//!   airgap-console inventory    lists every recovery point into inventory.json, then mails
//!                               new and cleared alerts (root); [--test-alert] [--alert-state <path>]
//!   airgap-console act <id>     carries out one action request (root)
//!   airgap-console overview     prints the page's data as JSON
//!   airgap-console guest-serve|guest-stop <run>_<vm>_<disk>
//!                               the read-only guest file system unit (root)

#[path = "../../shared/workstation_progress.rs"]
mod workstation_progress;

mod act;
mod alertmail;
mod application;
mod approvals;
mod b2meta;
mod browse;
mod cleanroom;
#[path = "../../shared/cloud.rs"]
mod cloud;
mod destinations;
mod engine;
mod engine_act;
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
mod operation_lock;
mod parse;
mod paths;
mod portable;
mod progress;
mod ratio;
mod reconcile;
mod recovery;
mod repo_setup;
mod reports;
#[path = "../../shared/repository.rs"]
mod repository;
mod serve;
mod site;
mod sources;
mod staged_vm;
mod sys;
#[cfg(test)]
mod testdir;
mod timefmt;
mod timers;
mod validate;
#[path = "../../shared/vmware_identity.rs"]
mod vmware_identity;
mod workstation_ops;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") => serve::main(),
        Some("register-export") => sources::register_export(&args[2..]),
        Some("archive-job") if args.len() == 3 => destinations::run(&args[2]),
        Some("run-job") if args.len() == 3 => jobs::run(&args[2]),
        Some("retry-job") if args.len() == 3 => jobs::retry(&args[2]),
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
        Some("b2-metrics") => b2meta::main(),
        Some("inventory") => inventory::main(args.get(2..).unwrap_or(&[])),
        Some("backup-progress") => progress::command(&args[2..]),
        Some("portable") => portable::command(&args[2..]),
        Some("overview") => serve::print_overview(),
        Some("cleanroom") => match cleanroom::command(&args[2..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        },
        Some("act") => act::main(args.get(2)),
        Some("guest-serve") => engine_act::guest_serve(args.get(2)),
        Some("guest-stop") => engine_act::guest_stop(args.get(2)),
        _ => {
            eprintln!(
                "usage: airgap-console serve | run-job JOB | retry-jobs | retry-job JOB | archive-job ID | import-forest ID | workstation-request | inventory-probe CONNECTION | b2-metrics | inventory [--test-alert] [--alert-state <path>] | act <request id> | overview | cleanroom list|show | backup-progress observe|observe-rollup|receive | portable keygen|export|preview|prepare | guest-serve <instance> | guest-stop <instance>"
            );
            ExitCode::from(2)
        }
    }
}
