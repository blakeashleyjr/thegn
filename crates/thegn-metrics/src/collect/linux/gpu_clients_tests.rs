use super::GpuClientsCollector;
use crate::collect::{
    Collector, CollectorId, CollectorSet, TickCtx,
    env::Env,
    frame::MonitorFrame,
    health::{Absent, Health},
    linux::drm_fdinfo::FdFs,
    registry::Registry,
    schedule::Mode,
};
use std::{
    io,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct FakeState {
    pids: Vec<u32>,
    start: u64,
    reads: usize,
    busy_ns: u64,
    descriptor_count: usize,
    drm_fd: u32,
    replacement_client_id: Option<u64>,
    omit_identity: bool,
}

#[derive(Clone, Default)]
struct FakeFdFs(Arc<Mutex<FakeState>>);

impl FdFs for FakeFdFs {
    fn list_pids(&mut self, out: &mut Vec<u32>) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.reads += 1;
        out.clear();
        out.extend_from_slice(&state.pids);
        Ok(())
    }
    fn start_time(&mut self, _pid: u32) -> io::Result<u64> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.reads += 1;
        Ok(state.start)
    }
    fn list_fds(&mut self, _pid: u32, out: &mut Vec<u32>) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.reads += 1;
        out.clear();
        if state.descriptor_count == 0 {
            out.push(3);
        } else {
            out.extend(0..state.descriptor_count as u32);
        }
        Ok(())
    }
    fn readlink(&mut self, _pid: u32, fd: u32, out: &mut [u8]) -> io::Result<usize> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state;
        state.reads += 1;
        let target = if fd == state.drm_fd || (state.descriptor_count == 0 && fd == 3) {
            b"/dev/dri/renderD128".as_slice()
        } else {
            b"/tmp/file".as_slice()
        };
        out[..target.len()].copy_from_slice(target);
        Ok(target.len())
    }
    fn read_fdinfo(&mut self, pid: u32, _fd: u32, out: &mut Vec<u8>) -> io::Result<usize> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.reads += 1;
        let amount = state.busy_ns;
        let client_id = state.replacement_client_id.unwrap_or(u64::from(pid));
        out.clear();
        if state.omit_identity {
            out.extend_from_slice(format!("drm-engine-gfx:\t{} ns\n", amount).as_bytes());
        } else {
            let fixture = format!(
                "drm-pdev:\t0000:03:00.0\ndrm-client-id:\t{}\ndrm-engine-gfx:\t{} ns\ndrm-resident-vram:\t4 KiB\n",
                client_id, amount
            );
            out.extend_from_slice(fixture.as_bytes());
        }
        Ok(out.len())
    }
}

#[test]
fn unchanged_client_after_first_six_hundred_fds_is_published_during_partial_rescan() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    {
        let mut state =
            fs.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pids = vec![41];
        state.start = 900;
        state.descriptor_count = 702;
        state.drm_fd = 700;
    }
    let mut collector = GpuClientsCollector::at(fs, &dri);
    collector.discover(&Env::default());
    let mut frame = MonitorFrame::default();
    for tick in 1..=2 {
        collector
            .sample(
                &TickCtx {
                    tick,
                    now_ms: tick * 100,
                },
                &mut frame,
            )
            .unwrap();
    }
    assert_eq!(frame.parts.gpu_clients.clients.len(), 1);
    collector
        .sample(
            &TickCtx {
                tick: 3,
                now_ms: 300,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.gpu_clients.clients.len(), 1);
    assert_eq!(frame.parts.gpu_clients.clients[0].client_id, 41);
}

#[test]
fn reused_fdinfo_identity_is_not_published_under_the_retained_client() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    {
        let mut state =
            fs.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pids = vec![41];
        state.start = 900;
        state.descriptor_count = 1202;
        state.drm_fd = 3;
    }
    let fs_state = fs.0.clone();
    let mut collector = GpuClientsCollector::at(fs, &dri);
    collector.discover(&Env::default());
    let mut frame = MonitorFrame::default();
    for tick in 1..=3 {
        collector
            .sample(
                &TickCtx {
                    tick,
                    now_ms: tick * 100,
                },
                &mut frame,
            )
            .unwrap();
    }
    assert_eq!(frame.parts.gpu_clients.clients.len(), 1);
    fs_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replacement_client_id = Some(99);
    collector
        .sample(
            &TickCtx {
                tick: 4,
                now_ms: 400,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.gpu_clients.clients.len(), 1);
    assert_eq!(frame.parts.gpu_clients.clients[0].client_id, 99);
}

#[test]
fn collector_publishes_two_clients_and_primes_then_reports_engine_deltas() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    {
        let mut state =
            fs.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pids = vec![41, 42];
        state.start = 900;
        state.busy_ns = 10_000_000;
    }
    let fs_state = fs.0.clone();
    let mut collector = GpuClientsCollector::at(fs, &dri);
    assert_eq!(collector.discover(&Env::default()), Health::Warming);
    let mut frame = MonitorFrame::default();
    collector
        .sample(
            &TickCtx {
                tick: 1,
                now_ms: 100,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.gpu_clients.clients.len(), 2);
    fs_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .busy_ns = 20_000_000;
    assert!(
        frame
            .parts
            .gpu_clients
            .clients
            .iter()
            .all(|row| row.engine_busy_pct[0].is_none())
    );
    collector
        .sample(
            &TickCtx {
                tick: 4,
                now_ms: 400,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.gpu_clients.clients.len(), 2);
    for row in &frame.parts.gpu_clients.clients {
        assert!(matches!(row.pid, 41 | 42));
        assert!(row.engine_busy_pct[0].is_some_and(|percent| (percent - 10.0).abs() < 0.001));
        assert_eq!(row.memory_resident, Some(4096));
    }
    assert_eq!(
        frame
            .parts
            .gpu_clients
            .clients
            .iter()
            .map(|row| row.pid)
            .collect::<Vec<_>>(),
        vec![41, 42]
    );
}

#[test]
fn memory_parser_converts_mib_and_reads_drm_total_regions() {
    let fdinfo =
        b"drm-resident-vram: 2 MiB\ndrm-resident-gtt: invalid KiB\ndrm-total-vram: 3 MiB\n";
    assert_eq!(super::memory_resident(fdinfo), Some(2 * 1024 * 1024));
    assert_eq!(super::memory_total(fdinfo), Some(3 * 1024 * 1024));
    let legacy = b"drm-memory-vram: 2 KiB\ndrm-memory-gtt: 3 KiB\n";
    assert_eq!(super::memory_resident(legacy), Some(5 * 1024));
    assert_eq!(super::memory_total(legacy), None);
}

#[test]
fn close_clears_scanner_client_state() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    {
        let mut state =
            fs.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pids = vec![41];
        state.start = 900;
    }
    let mut collector = GpuClientsCollector::at(fs, &dri);
    assert_eq!(collector.discover(&Env::default()), Health::Warming);
    collector
        .sample(
            &TickCtx {
                tick: 1,
                now_ms: 100,
            },
            &mut MonitorFrame::default(),
        )
        .unwrap();
    assert_eq!(
        collector
            .scanner
            .as_ref()
            .expect("injected scanner")
            .clients()
            .len(),
        1
    );
    collector.close();
    assert!(
        collector
            .scanner
            .as_ref()
            .expect("injected scanner")
            .clients()
            .is_empty()
    );
}

#[test]
fn pid_reuse_restarts_the_client_delta_baseline() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    {
        let mut state =
            fs.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pids = vec![41];
        state.start = 900;
    }
    let fs_state = fs.0.clone();
    let mut collector = GpuClientsCollector::at(fs, &dri);
    collector.discover(&Env::default());
    let mut frame = MonitorFrame::default();
    collector
        .sample(
            &TickCtx {
                tick: 1,
                now_ms: 100,
            },
            &mut frame,
        )
        .unwrap();
    collector
        .sample(
            &TickCtx {
                tick: 2,
                now_ms: 200,
            },
            &mut frame,
        )
        .unwrap();
    fs_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .start = 901;
    collector
        .sample(
            &TickCtx {
                tick: 3,
                now_ms: 300,
            },
            &mut frame,
        )
        .unwrap();
    assert!(frame.parts.gpu_clients.clients[0].engine_busy_pct[0].is_none());
}

#[test]
fn missing_dri_root_is_absent_no_hardware() {
    let root = tempfile::tempdir().unwrap();
    let collector = GpuClientsCollector::at(FakeFdFs::default(), root.path().join("missing"));
    let mut boxed: Box<dyn Collector> = Box::new(collector);
    assert_eq!(
        boxed.discover(&Env::default()),
        Health::Absent(Absent::NoHardware)
    );
}

#[test]
fn registry_does_no_fd_operations_when_only_all_non_visible_ids_are_demanded() {
    let root = tempfile::tempdir().unwrap();
    let dri = root.path().join("dri");
    std::fs::create_dir(&dri).unwrap();
    let fs = FakeFdFs::default();
    fs.0.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pids = vec![41];
    let state = fs.0.clone();
    let mut registry = Registry::new(vec![Box::new(GpuClientsCollector::at(fs, &dri))]);
    registry.discover(&Env::default());
    let mut demand = CollectorSet::empty();
    for id in CollectorId::ALL {
        if !id.visible_only() {
            demand.insert(id);
        }
    }
    let mut frame = MonitorFrame::default();
    for tick in 0..8 {
        registry.tick(
            Mode::Open,
            demand,
            &TickCtx {
                tick,
                now_ms: tick * 100,
            },
            &mut frame,
        );
    }
    assert_eq!(
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reads,
        0
    );
}
