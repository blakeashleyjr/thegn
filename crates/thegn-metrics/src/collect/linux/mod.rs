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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const CHILD_ENV: &str = "THEGN_METRICS_PRIVATE_FIXTURE_UMASK_CHILD";
    const TEST_NAME: &str =
        "collect::linux::tests::private_fixture_directories_ignore_a_permissive_umask";

    #[test]
    fn private_fixture_directories_ignore_a_permissive_umask() {
        if std::env::var_os(CHILD_ENV).is_some() {
            for dir in [super::private_tempdir(), super::private_tempdir_in("/tmp")] {
                let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
                assert_eq!(
                    mode & 0o077,
                    0,
                    "fixture root {:?} exposed group/other permissions",
                    dir.path()
                );
            }
            return;
        }

        let executable = std::env::current_exe().expect("test executable path");
        let mut command = Command::new(executable);
        command
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_ENV, "1");
        // SAFETY: the pre-exec closure only invokes umask, which is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                // SAFETY: this changes only the child process's file-creation mask.
                libc::umask(0);
                Ok(())
            });
        }
        let output = command.output().expect("run permissive-umask child");
        assert!(
            output.status.success(),
            "status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
