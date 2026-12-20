//! Linux collectors for the Phase-1 shared-reader families; implementations land with owner lanes.
pub mod amd_smu;
pub mod cgroup;
pub mod cgroup_slice;
pub mod container_scopes;
pub mod containers_stats;
pub mod cpu_idle;
pub mod cpu_irq;
pub mod cpu_sched;
pub mod cpu_stat;
pub mod cpu_topology;
pub mod cpufreq;
pub mod disk_topology;
pub mod diskstats;
pub mod drm_fdinfo;
pub mod gpu_amd;
pub mod gpu_clients;
pub mod gpu_discover;
pub mod hwmon;
pub mod loadavg;
pub mod meminfo;
pub mod mounts_fs;
pub mod net_attrib;
pub mod net_sockets;
pub mod net_wifi;
pub mod netdev;
pub mod netlink;
pub mod nl80211;
pub mod power_supply;
pub mod powercap;
pub(crate) mod proc_backend;
pub mod procfile;
pub mod psi;
pub(crate) mod slice_scopes;
pub mod sock_diag;
pub mod swap_zram;
pub mod thermal_zones;
pub mod uptime;
pub mod vmstat;

#[cfg(test)]
pub(crate) fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[cfg(test)]
pub(crate) fn private_tempdir_in(path: impl AsRef<std::path::Path>) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(path)
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::{private_tempdir, private_tempdir_in};
    use nix::sys::stat::{Mode, umask};
    use std::os::unix::fs::PermissionsExt;

    struct UmaskGuard(Mode);

    impl UmaskGuard {
        fn set(mode: Mode) -> Self {
            Self(umask(mode))
        }
    }

    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            umask(self.0);
        }
    }

    #[test]
    fn private_fixture_directories_ignore_a_permissive_umask() {
        let _guard = UmaskGuard::set(Mode::empty());
        for dir in [private_tempdir(), private_tempdir_in("/tmp")] {
            let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "fixture root {:?} exposed group/other permissions",
                dir.path()
            );
        }
    }
}
