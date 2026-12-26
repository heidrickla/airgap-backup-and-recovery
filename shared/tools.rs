//! Programs that Airgap runs and a new server may lack. The engine and the Console say the same
//! about one that is missing: what it is and how to get it.

use std::{io, path::Path};

pub(crate) const GOVC_ADDRESS: &str =
    "https://github.com/vmware/govmomi/releases/download/v0.55.1/govc_Linux_x86_64.tar.gz";
pub(crate) const GOVC_PLACE: &str = "/usr/local/bin/govc";

/// The step that adds govc by hand, as the end of a sentence.
pub(crate) fn govc_by_hand() -> String {
    format!(
        "download {GOVC_ADDRESS}, unpack it and run `sudo install -m 0755 govc {GOVC_PLACE}` on this server."
    )
}

/// What to do about `program`, when it did not start because it is not there.
pub(crate) fn missing(program: &str, e: &io::Error) -> Option<String> {
    (e.kind() == io::ErrorKind::NotFound).then(|| lacking(program))?
}

pub(crate) fn lacking(program: &str) -> Option<String> {
    match Path::new(program).file_name()?.to_str()? {
        "govc" => Some(format!(
            "govc is missing, the program Airgap reaches VMware with: {}",
            govc_by_hand()
        )),
        "curl" => Some("curl is missing: install the package curl, then try again.".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_program_that_is_not_there_is_called_missing() {
        let e = io::Error::from(io::ErrorKind::NotFound);
        let said = missing("govc", &e).unwrap();
        assert!(said.contains(GOVC_ADDRESS) && said.contains(GOVC_PLACE));
        assert!(missing("/usr/bin/curl", &e).unwrap().contains("curl"));
        assert_eq!(missing("true", &e), None);
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(missing("govc", &e), None);
    }
}
