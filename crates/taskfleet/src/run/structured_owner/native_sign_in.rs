//! Attest the native directory actually used by a read-only status command.
//! No credential files, child output or absolute home paths enter the result.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::Serialize;
use serde_json::{json, Value};

use super::writer_fence;

pub(super) enum Status {
    Present,
    Required,
}

#[derive(Serialize)]
pub(super) struct Store {
    kind: &'static str,
    owner_uid: u32,
    id: String,
    relative_path: Option<String>,
}

pub(super) enum Probe {
    Unqualified,
    Unknown,
    Qualified(Status, Store),
}

impl Probe {
    pub(super) fn observe(
        path: &Path,
        kind: &'static str,
        probe: impl FnOnce() -> Option<Status>,
    ) -> Self {
        let identity = |dir: &File| dir.metadata().ok().map(|m| (m.uid(), m.dev(), m.ino()));
        let open = || {
            (path.canonicalize().ok()?.as_os_str() == path.as_os_str())
                .then(|| writer_fence::open_directory(path, 1, false).ok())?
        };
        let Some(dir) = open() else {
            return Self::Unqualified;
        };
        let Some((owner_uid, dev, ino)) = identity(&dir) else {
            return Self::Unqualified;
        };
        let Some(status) = probe() else {
            return Self::Unknown;
        };
        // Hold the original directory through the post-probe comparison so its
        // inode cannot be recycled. Never attest a replaced native profile.
        if open().and_then(|current| identity(&current)) != Some((owner_uid, dev, ino)) {
            return Self::Unknown;
        }
        let relative_path = std::env::var_os("HOME")
            .filter(|s| Path::new(s).is_absolute())
            .and_then(|home| std::fs::canonicalize(home).ok())
            .and_then(|home| {
                let relative = path.strip_prefix(home).ok()?;
                Some(if relative.as_os_str().is_empty() {
                    ".".into()
                } else {
                    relative.to_str()?.into()
                })
            });
        Self::Qualified(
            status,
            Store {
                kind,
                owner_uid,
                id: format!("fs-v1:{dev}:{ino}"),
                relative_path,
            },
        )
    }

    pub(super) fn status(&self) -> &'static str {
        match self {
            Self::Qualified(Status::Present, _) => "present",
            Self::Qualified(Status::Required, _) => "required",
            Self::Unqualified | Self::Unknown => "unknown",
        }
    }

    pub(super) fn attestation(&self) -> Value {
        let (qualification, store) = match self {
            Self::Qualified(_, store) => ("qualified", Some(store)),
            Self::Unqualified => ("unqualified", None),
            Self::Unknown => ("unknown", None),
        };
        json!({"qualification": qualification, "native_store": store})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn attest_only_the_same_private_store_after_a_recognized_reply() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agent");
        let create = || {
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        };
        assert!(matches!(
            Probe::observe(&path, "pi_agent_dir", || panic!("missing store")),
            Probe::Unqualified
        ));
        assert!(matches!(
            Probe::observe(Path::new("/"), "pi_agent_dir", || panic!(
                "nonprivate store"
            )),
            Probe::Unqualified
        ));
        create();
        let probe = Probe::observe(&path, "pi_agent_dir", || Some(Status::Required));
        let m = path.metadata().unwrap();
        assert_eq!(probe.status(), "required");
        assert_eq!(
            probe.attestation()["native_store"]["id"],
            format!("fs-v1:{}:{}", m.dev(), m.ino())
        );
        assert_eq!(probe.attestation()["native_store"]["owner_uid"], m.uid());
        assert!(matches!(
            Probe::observe(&path, "pi_agent_dir", || None),
            Probe::Unknown
        ));
        let replaced = Probe::observe(&path, "pi_agent_dir", || {
            fs::rename(&path, root.path().join("old")).unwrap();
            create();
            Some(Status::Present)
        });
        assert_eq!(replaced.status(), "unknown");
        assert_eq!(
            replaced.attestation(),
            json!({"qualification":"unknown", "native_store":null})
        );
    }
}
