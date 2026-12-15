use super::view::{
    HEALTH, IFACE_CAP, INTERFACES, NetworkModel, NetworkView, OWNERS, THROUGHPUT, WIFI,
};
use crate::telemetry::{ScaleMode, TelemetryHistory, Window};
use crate::{
    caps,
    compositor::Rect,
    monitor::board::{Board, TabView},
};
use std::sync::Arc;
use termwiz::surface::Surface;
use thegn_core::termcaps::{ColorDepth, UnicodeLevel};
use thegn_metrics::collect::{
    CollectorId, CollectorSet,
    frame::MonitorFrame,
    health::Health,
    instances::InstanceId,
    model::net_attrib::{NetAttribution, OwnerRates},
    model::net_wifi::{InlineBytes, WifiRow},
    model::netdev::{IfaceSample, ScopeTotal},
    policy::cgroup_classify::OwnerKind,
    policy::net_scope::{IfaceKind, Scope},
};

fn iface(id: u16, name: &[u8], scope: Scope, rx: f64, tx: f64) -> IfaceSample {
    IfaceSample {
        id: InstanceId(id),
        name: thegn_metrics::collect::model::netdev::IfaceName::new(name),
        kind: match scope {
            Scope::Physical => IfaceKind::Ethernet,
            Scope::Vpn => IfaceKind::Wireguard,
            _ => IfaceKind::Unknown,
        },
        scope,
        rx_bps: Some(rx),
        tx_bps: Some(tx),
        rx_pps: Some(rx / 100.0),
        tx_pps: Some(tx / 100.0),
        rx_errs_ps: Some(f64::from(id % 3)),
        tx_errs_ps: Some(0.0),
        rx_drop_ps: Some(0.0),
        tx_drop_ps: Some(0.0),
        ..IfaceSample::default()
    }
}

fn frame(tick: u16, order: &[u16]) -> MonitorFrame {
    let mut frame = MonitorFrame::default();
    frame.health[CollectorId::Netdev.index()] = Health::Ok;
    frame.health[CollectorId::NetWifi.index()] = Health::Ok;
    frame.sampled.insert(CollectorId::Netdev);
    frame.sampled.insert(CollectorId::NetWifi);
    frame.parts.net_wifi.revision = u64::from(tick);
    let mut ssid = InlineBytes::default();
    ssid.set(format!("test-net-{tick}").as_bytes());
    frame.parts.net_wifi.ifaces.push(WifiRow {
        ifindex: 7,
        name: {
            let mut name = InlineBytes::default();
            name.set(b"wlan0");
            name
        },
        ssid: Some(ssid),
        bssid_masked: Some("aa:bb:xx:ee:ff"),
        freq_mhz: Some(5180 + u32::from(tick % 3) * 20),
        width_mhz: Some(80),
        signal_dbm: Some(-54 + i8::try_from(tick % 4).expect("small signal delta")),
        signal_avg_dbm: Some(-55),
        tx_retries: Some(u32::from(tick)),
        tx_failed: Some(u32::from(tick / 2)),
        connected_secs: Some(u32::from(tick) * 60),
        ..WifiRow::default()
    });
    frame.parts.netdev.ifaces = order
        .iter()
        .map(|id| {
            let scope = if *id == 9 {
                Scope::Vpn
            } else {
                Scope::Physical
            };
            iface(
                *id,
                format!("if{id}").as_bytes(),
                scope,
                f64::from(tick) * 17.0 + f64::from(*id),
                f64::from(tick) * 9.0 + f64::from(*id),
            )
        })
        .collect();
    let physical_rx = frame
        .parts
        .netdev
        .ifaces
        .iter()
        .filter(|item| item.scope == Scope::Physical)
        .filter_map(|item| item.rx_bps)
        .sum();
    let physical_tx = frame
        .parts
        .netdev
        .ifaces
        .iter()
        .filter(|item| item.scope == Scope::Physical)
        .filter_map(|item| item.tx_bps)
        .sum();
    frame.parts.netdev.totals[Scope::Physical.index()] = ScopeTotal {
        rx_bps: Some(physical_rx),
        tx_bps: Some(physical_tx),
    };
    frame.parts.netdev.all = ScopeTotal {
        rx_bps: Some(
            frame
                .parts
                .netdev
                .ifaces
                .iter()
                .filter_map(|item| item.rx_bps)
                .sum(),
        ),
        tx_bps: Some(
            frame
                .parts
                .netdev
                .ifaces
                .iter()
                .filter_map(|item| item.tx_bps)
                .sum(),
        ),
    };
    frame
}

fn telemetry_history() -> TelemetryHistory {
    let mut history = TelemetryHistory::default();
    for tick in 0..120_u64 {
        history.push(
            &thegn_metrics::StatsSnapshot {
                net_bps: Some((20_000 + tick * 1_700, 8_000 + tick * 630)),
                ..thegn_metrics::StatsSnapshot::default()
            },
            1_000 + tick * 1_000,
        );
    }
    history
}

fn lines(surface: &Surface) -> Vec<String> {
    surface
        .screen_lines()
        .iter()
        .map(|line| {
            line.visible_cells()
                .map(|cell| cell.str().to_owned())
                .collect()
        })
        .collect()
}

fn fill_ratio(surface: &Surface, area: Rect) -> f32 {
    let (cols, rows) = surface.dimensions();
    let x0 = area.x.min(cols);
    let y0 = area.y.min(rows);
    let x1 = area.x.saturating_add(area.cols).min(cols);
    let y1 = area.y.saturating_add(area.rows).min(rows);
    let cells = x1.saturating_sub(x0).saturating_mul(y1.saturating_sub(y0));
    if cells == 0 {
        return 0.0;
    }
    let occupied: usize = surface
        .screen_lines()
        .iter()
        .enumerate()
        .filter(|(y, _)| *y >= y0 && *y < y1)
        .flat_map(|(_, line)| line.visible_cells())
        .filter(|cell| {
            let x = cell.cell_index();
            x >= x0
                && x < x1
                && !cell.str().is_empty()
                && cell.str() != " "
                && cell.str() != "\u{2800}"
        })
        .map(|cell| cell.width())
        .sum();
    occupied as f32 / cells as f32
}

#[test]
fn mirrored_sources_use_physical_or_all_and_interface_history_follows_ids() {
    let mut model = NetworkModel::default();
    let first = frame(1, &[1, 2, 9]);
    model.absorb_frame(&first);
    assert_eq!(model.total, first.parts.netdev.physical_or_all());
    assert_ne!(model.total, first.parts.netdev.all);
    let retained = model
        .interfaces
        .iter()
        .find(|entry| entry.id == InstanceId(1))
        .expect("interface inserted")
        .rx
        .len;
    model.absorb_frame(&frame(2, &[2, 1, 9]));
    let after = model
        .interfaces
        .iter()
        .find(|entry| entry.id == InstanceId(1))
        .expect("interface retained after reorder");
    assert_eq!(after.rx.len, retained + 1);
    assert_eq!(after.sample.name.as_str(), "if1");
    let mut values = [0.0; 2];
    let len = after.rx.copy_ordered(&mut values);
    assert_eq!(&values[..len], &[18.0, 35.0]);
}

#[test]
fn reused_interface_slot_starts_with_only_the_new_interfaces_sample() {
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame(1, &[0, 1, 2, 3, 4, 5, 6, 7]));
    model.absorb_frame(&frame(2, &[1, 2, 3, 4, 5, 6, 7, 8]));
    let replacement = model
        .interfaces
        .iter()
        .find(|entry| entry.id == InstanceId(8))
        .expect("replacement interface occupies the dropped slot");
    assert_eq!(replacement.rx.len, 1);
    let mut values = [0.0; 1];
    assert_eq!(replacement.rx.copy_ordered(&mut values), 1);
    assert_eq!(values, [42.0]);
}

#[test]
fn interface_slots_are_capped_and_absorb_capacity_stays_warm() {
    let mut model = NetworkModel::default();
    let ids: Vec<u16> = (0..12).collect();
    model.absorb_frame(&frame(1, &ids));
    assert_eq!(model.interfaces.len(), IFACE_CAP);
    assert_eq!(model.overflow, 4);
    let capacities = (
        model.interfaces.capacity(),
        model.error_history.values.capacity(),
        model.drop_history.values.capacity(),
        model
            .interfaces
            .iter()
            .map(|item| (item.rx.values.capacity(), item.tx.values.capacity()))
            .collect::<Vec<_>>(),
    );
    for tick in 2..1002_u16 {
        model.absorb_frame(&frame(tick, &ids));
    }
    assert_eq!(model.interfaces.capacity(), capacities.0);
    assert_eq!(model.error_history.values.capacity(), capacities.1);
    assert_eq!(model.drop_history.values.capacity(), capacities.2);
    assert_eq!(
        model
            .interfaces
            .iter()
            .map(|item| (item.rx.values.capacity(), item.tx.values.capacity()))
            .collect::<Vec<_>>(),
        capacities.3
    );
}

#[test]
fn wifi_panel_shows_ssid_masked_bssid_and_signal_without_raw_mac() {
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame(1, &[1]));
    let view = NetworkView(&model);
    let placed = Board::default()
        .placed(&view, Rect::full(240, 60))
        .into_iter()
        .find(|panel| panel.id == WIFI)
        .expect("NetWifi health is available, so Wi-Fi panel is placed")
        .rect;
    let mut surface = Surface::new(240, 60);
    caps::test_override::with_unicode(UnicodeLevel::Full, || {
        caps::test_override::with_color(ColorDepth::Truecolor, || {
            Board::default().paint(&view, &mut surface, Rect::full(240, 60), 0, &[]);
        })
    });
    let rendered = lines(&surface).join("\n");
    assert!(rendered.contains("test-net-1"), "SSID missing: {rendered}");
    assert!(
        rendered.contains("aa:bb:xx:ee:ff"),
        "masked BSSID missing: {rendered}"
    );
    assert!(rendered.contains("-53 dBm"), "signal missing: {rendered}");
    assert!(
        rendered.contains("avg -55"),
        "average signal missing: {rendered}"
    );
    assert!(rendered.contains("5 GHz (5200 MHz)"));
    assert!(rendered.contains("80 MHz"));
    assert!(
        rendered.contains("1 / 0"),
        "retry/failure counts missing: {rendered}"
    );
    assert!(
        rendered.contains("1m"),
        "connected time missing: {rendered}"
    );
    assert!(placed.rows > 0);
    let screen_lines = surface.screen_lines();
    let newest = screen_lines[placed.y + 2]
        .visible_cells()
        .find(|cell| cell.cell_index() == placed.x + placed.cols - 2)
        .expect("Wi-Fi sparkline reaches its last inner column");
    assert_ne!(
        newest.str(),
        " ",
        "newest signal sample is not right-aligned"
    );
    assert_ne!(newest.str(), "\u{2800}", "newest signal sample is blank");
    assert!(view.demand(WIFI).contains(CollectorId::NetWifi));

    let mut narrow_surface = Surface::new(100, 30);
    Board::default().paint(&view, &mut narrow_surface, Rect::full(100, 30), 0, &[]);
    let narrow_row = lines(&narrow_surface)
        .into_iter()
        .find(|line| line.contains("wlan0"))
        .expect("Wi-Fi interface row is visible at 100x30");
    assert!(
        narrow_row.contains("1 / 0"),
        "retry/failure counts missing: {narrow_row}"
    );
    assert!(
        narrow_row.contains("1m"),
        "connected time missing: {narrow_row}"
    );

    let mut no_wifi = frame(2, &[1]);
    no_wifi.health[CollectorId::NetWifi.index()] =
        Health::Absent(thegn_metrics::collect::health::Absent::NotImplemented);
    model.absorb_frame(&no_wifi);
    let absent_view = NetworkView(&model);
    assert!(
        !Board::default()
            .placed(&absent_view, Rect::full(240, 60))
            .iter()
            .any(|panel| panel.id == WIFI)
    );
    let absent_demand = Board::default()
        .placed(&absent_view, Rect::full(240, 60))
        .iter()
        .fold(CollectorSet::empty(), |mut set, panel| {
            for collector in absent_view.demand(panel.id).iter() {
                set.insert(collector);
            }
            set
        });
    assert!(!absent_demand.contains(CollectorId::NetWifi));

    let mut missing_signal = frame(3, &[1]);
    missing_signal.parts.net_wifi.ifaces[0].signal_dbm = None;
    let mut missing_model = NetworkModel::default();
    missing_model.absorb_frame(&missing_signal);
    let mut missing_surface = Surface::new(240, 60);
    let missing_view = NetworkView(&missing_model);
    Board::default().paint(
        &missing_view,
        &mut missing_surface,
        Rect::full(240, 60),
        0,
        &[],
    );
    let missing_row = lines(&missing_surface)
        .into_iter()
        .find(|line| line.contains("wlan0"))
        .expect("Wi-Fi interface row is visible");
    assert!(missing_row.contains(&format!("{} avg -55", caps::active_glyphs().emdash)));
    assert!(!missing_row.contains(" 0 dBm"));
    assert!(missing_model.wifi[0].signal.values[0].is_nan());
}

#[test]
fn wifi_new_interfaces_do_not_evict_unvisited_live_slots() {
    let mut first = frame(1, &[1]);
    let mut existing = first.parts.net_wifi.ifaces[0].clone();
    existing.ifindex = 8;
    let mut existing_name = InlineBytes::default();
    existing_name.set(b"wlan8");
    existing.name = existing_name;
    first.parts.net_wifi.ifaces.push(existing);
    let mut model = NetworkModel::default();
    model.absorb_frame(&first);

    let mut second = frame(2, &[1]);
    let mut newcomer = second.parts.net_wifi.ifaces[0].clone();
    newcomer.ifindex = 9;
    let mut newcomer_name = InlineBytes::default();
    newcomer_name.set(b"wlan9");
    newcomer.name = newcomer_name;
    let mut retained_sample = second.parts.net_wifi.ifaces[0].clone();
    retained_sample.signal_dbm = Some(-54);
    let existing = first.parts.net_wifi.ifaces[1].clone();
    second.parts.net_wifi.ifaces = vec![newcomer, retained_sample, existing];
    model.absorb_frame(&second);

    let retained = model
        .wifi
        .iter()
        .find(|entry| entry.ifindex == 7)
        .expect("existing interface retains its slot");
    assert_eq!(retained.signal.len, 2);
    assert_eq!(retained.signal.values[0], -53.0);
    assert_eq!(retained.signal.values[1], -54.0);
}

#[test]
fn wifi_signal_ring_stays_warm_after_one_thousand_absorbs() {
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame(1, &[1]));
    let ring_capacity = model.wifi[0].signal.values.capacity();
    for tick in 2..1002_u16 {
        model.absorb_frame(&frame(tick, &[1]));
    }
    assert_eq!(model.wifi[0].signal.values.capacity(), ring_capacity);
    assert_eq!(model.wifi[0].signal.len, 120);
    let view = NetworkView(&model);
    let wifi = Board::default()
        .placed(&view, Rect::full(240, 60))
        .into_iter()
        .find(|panel| panel.id == WIFI)
        .expect("Wi-Fi panel is placed")
        .rect;
    let mut surface = Surface::new(240, 60);
    caps::test_override::with_unicode(UnicodeLevel::Full, || {
        Board::default().paint(&view, &mut surface, Rect::full(240, 60), 0, &[]);
    });
    let screen_lines = surface.screen_lines();
    let newest = screen_lines[wifi.y + 2]
        .visible_cells()
        .find(|cell| cell.cell_index() == wifi.x + wifi.cols - 2)
        .expect("newest Wi-Fi sample occupies the last inner column");
    assert_ne!(newest.str(), " ");
    assert_ne!(newest.str(), "\u{2800}");
}

#[test]
fn cloned_warming_rings_keep_their_logical_capacity() {
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame(1, &[1]));
    let mut cloned = model.clone();
    for tick in 2..40_u16 {
        cloned.absorb_frame(&frame(tick, &[1]));
    }
    let history = cloned
        .interfaces
        .iter()
        .find(|entry| entry.id == InstanceId(1))
        .expect("interface history remains present");
    assert_eq!(history.rx.len, 32);
}

#[test]
fn warming_interfaces_show_ellipsis_and_demands_are_static_netdev() {
    let mut frame = MonitorFrame::default();
    let mut warming_iface = iface(1, b"eth0", Scope::Physical, 0.0, 0.0);
    warming_iface.rx_bps = None;
    warming_iface.tx_bps = None;
    frame.parts.netdev.ifaces.push(warming_iface);
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame);
    assert_eq!(model.health, Health::Warming);
    let view = NetworkView(&model);
    for panel in [THROUGHPUT, INTERFACES, HEALTH] {
        let mut expected = CollectorSet::empty();
        expected.insert(CollectorId::Netdev);
        assert_eq!(view.demand(panel), expected);
    }
    let mut surface = Surface::new(100, 30);
    Board::default().paint(&view, &mut surface, Rect::full(100, 30), 0, &[]);
    let throughput = Board::default()
        .placed(&view, Rect::full(100, 30))
        .into_iter()
        .find(|panel| panel.id == THROUGHPUT)
        .expect("throughput panel is placed")
        .rect;
    let warming_lines = lines(&surface);
    assert!(warming_lines[throughput.y + 2].contains(caps::active_glyphs().ellipsis));
    assert!(
        warming_lines
            .join("\n")
            .contains(caps::active_glyphs().ellipsis)
    );
    let mut absent = frame;
    absent.health[CollectorId::Netdev.index()] =
        Health::Absent(thegn_metrics::collect::health::Absent::NoPermission);
    model.absorb_frame(&absent);
    let absent_view = NetworkView(&model);
    for panel in [THROUGHPUT, INTERFACES, HEALTH] {
        assert!(absent_view.demand(panel).is_empty());
    }
    let mut absent_surface = Surface::new(100, 30);
    Board::default().paint(
        &absent_view,
        &mut absent_surface,
        Rect::full(100, 30),
        0,
        &[],
    );
    let absent_lines = lines(&absent_surface);
    let absent_rendered = absent_lines.join("\n");
    let absent_throughput = Board::default()
        .placed(&absent_view, Rect::full(100, 30))
        .into_iter()
        .find(|panel| panel.id == THROUGHPUT)
        .expect("throughput panel remains placed when Netdev is absent")
        .rect;
    let absent_rate_row = &absent_lines[absent_throughput.y + 2];
    assert!(
        absent_rendered.contains("root-only"),
        "root-only chip missing: {absent_rendered}"
    );
    assert!(absent_rendered.contains(caps::glyph(caps::Glyph::Lock)));
    assert!(
        absent_rendered
            .lines()
            .any(|line| line.contains("eth0") && line.contains("root-only"))
    );
    assert!(absent_rate_row.contains(caps::glyph(caps::Glyph::Lock)));
    assert!(!absent_rate_row.contains(caps::active_glyphs().ellipsis));
}

#[test]
fn short_throughput_history_is_right_aligned_and_scaled() {
    let mut model = NetworkModel::default();
    model.absorb_frame(&frame(1, &[1]));
    model.absorb_frame(&frame(2, &[1]));
    let mut history = TelemetryHistory::default();
    for tick in 0..3_u64 {
        history.push(
            &thegn_metrics::StatsSnapshot {
                net_bps: Some((10_000 + tick * 2_000, 5_000 + tick * 1_000)),
                ..thegn_metrics::StatsSnapshot::default()
            },
            1_000 + tick * 1_000,
        );
    }
    model.absorb_history(&history, Window::from_secs(10), ScaleMode::Window, 4_000);
    let view = NetworkView(&model);
    let area = Rect::full(100, 30);
    let throughput = Board::default()
        .placed(&view, area)
        .into_iter()
        .find(|panel| panel.id == THROUGHPUT)
        .expect("throughput panel is placed")
        .rect;
    let mut surface = Surface::new(100, 30);
    caps::test_override::with_unicode(UnicodeLevel::Full, || {
        caps::test_override::with_color(ColorDepth::Truecolor, || {
            Board::default().paint(&view, &mut surface, area, 0, &[]);
        })
    });
    let (cols, _) = surface.dimensions();
    let right_x = (throughput.x + throughput.cols - 2).min(cols - 1);
    let graph_y = throughput.y + 3;
    let screen_lines = surface.screen_lines();
    let cell = screen_lines[graph_y]
        .visible_cells()
        .find(|cell| cell.cell_index() == right_x)
        .expect("rightmost graph cell exists");
    assert_ne!(
        cell.str(),
        "\u{2800}",
        "trailing telemetry gap must draw the held throughput value"
    );
    let mut rx = [0.0; super::view::TELEMETRY_HISTORY];
    let len = model.history_rx.copy_ordered(&mut rx);
    assert!(len > 3);
    assert_eq!(rx[len - 1], rx[len - 2]);
    let rendered = lines(&surface).join("\n");
    assert!(rendered.contains("window"));
    assert!(lines(&surface)[throughput.y + throughput.rows - 2].contains("tx"));
}

#[test]
fn interior_telemetry_gap_keeps_its_bucket_position() {
    let mut history = TelemetryHistory::default();
    history.push(
        &thegn_metrics::StatsSnapshot {
            net_bps: Some((10_000, 5_000)),
            ..thegn_metrics::StatsSnapshot::default()
        },
        1_000,
    );
    history.push(
        &thegn_metrics::StatsSnapshot {
            net_bps: None,
            ..thegn_metrics::StatsSnapshot::default()
        },
        2_000,
    );
    history.push(
        &thegn_metrics::StatsSnapshot {
            net_bps: Some((30_000, 15_000)),
            ..thegn_metrics::StatsSnapshot::default()
        },
        3_000,
    );
    let mut model = NetworkModel::default();
    model.absorb_history(&history, Window::from_secs(4), ScaleMode::Window, 4_000);
    let mut rx = [0.0; super::view::TELEMETRY_HISTORY];
    let len = model.history_rx.copy_ordered(&mut rx);
    assert_eq!(
        len, 360,
        "retained ring must preserve its span after leading gaps"
    );
    assert!(rx[120..240].iter().all(|value| *value == 1.0 / 3.0));
    assert!(
        rx[240..len].iter().any(|value| value.is_finite()),
        "later sample shifted away"
    );
    assert!(
        rx[240..len]
            .iter()
            .all(|value| (*value - 1.0).abs() <= f32::EPSILON)
    );
}

#[test]
fn snapshots_cover_view_sizes_capabilities_and_static_demand() {
    let sizes = [(100, 30), (160, 45), (240, 60)];
    let levels = [
        (UnicodeLevel::Full, ColorDepth::Truecolor),
        (UnicodeLevel::Full, ColorDepth::Ansi16),
        (UnicodeLevel::Ascii, ColorDepth::None),
    ];
    let ids: Vec<u16> = (0..8).collect();
    let mut fill_ratios = Vec::new();
    let mut model = NetworkModel::default();
    for tick in 1..121_u16 {
        let mut sample = frame(tick, &ids);
        sample.sampled.insert(CollectorId::NetSockets);
        sample.health[CollectorId::NetSockets.index()] = Health::Ok;
        sample.parts.net_sockets.attribution_interval_ms = Some(5_000);
        sample.parts.net_sockets.physical_known = true;
        sample.parts.net_sockets.attribution = NetAttribution {
            owners: vec![OwnerRates {
                cgroup_id: u64::from(tick % 4),
                path: Arc::from(&b"/user.slice/app.slice"[..]),
                kind: OwnerKind::App,
                name: Arc::from(format!("app-{}", tick % 4).into_bytes()),
                rx_bytes: u64::from(tick) * 30,
                tx_bytes: u64::from(tick) * 20,
            }],
            unattributed_rx: u64::from(tick) * 5,
            unattributed_tx: u64::from(tick) * 3,
            truncated: false,
        };
        model.absorb_frame(&sample);
    }
    model.absorb_history(
        &telemetry_history(),
        Window::from_secs(120),
        ScaleMode::Window,
        121_000,
    );
    let view = NetworkView(&model);
    for (cols, rows) in sizes {
        for (unicode, depth) in levels {
            let mut surface = Surface::new(cols, rows);
            caps::test_override::with_unicode(unicode, || {
                caps::test_override::with_color(depth, || {
                    Board::default().paint(&view, &mut surface, Rect::full(cols, rows), 0, &[]);
                })
            });
            let rendered = lines(&surface).join("\n");
            assert!(rendered.contains("Network throughput"));
            let placed = Board::default().placed(&view, Rect::full(cols, rows));
            if placed.iter().any(|panel| panel.id == OWNERS) {
                assert!(rendered.contains("Network owners"));
            }
            assert!(rendered.contains("Interfaces"));
            assert!(rendered.contains("eth"));
            if placed_contains_wifi(&view, Rect::full(cols, rows)) {
                assert!(rendered.contains("Wi-Fi interfaces"));
            }
            let expected = placed.iter().fold(CollectorSet::empty(), |mut set, panel| {
                for collector in view.demand(panel.id).iter() {
                    set.insert(collector);
                }
                set
            });
            assert_eq!(
                Board::default()
                    .demand(&view, Rect::full(cols, rows), 1000)
                    .collectors,
                expected
            );
            if unicode == UnicodeLevel::Ascii {
                assert!(rendered.is_ascii());
            }
            if cols == 240 {
                let fill = fill_ratio(&surface, Rect::full(cols, rows));
                fill_ratios.push((cols, rows, unicode, depth, fill));
            }
        }
    }
    let ratio_report = fill_ratios
        .iter()
        .map(|(cols, rows, unicode, depth, fill)| {
            format!("{fill:.3} at {cols}x{rows} {unicode:?}/{depth:?}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    for (cols, rows, unicode, depth, fill) in fill_ratios {
        // density follow-up (batch 53): estimated, primary sets from the printed value
        assert!(
            fill >= 0.30,
            "fill ratio {fill:.3} at {cols}x{rows} {unicode:?}/{depth:?}; all: {ratio_report}"
        );
    }
}

#[test]
fn owners_panel_snapshot_demand_and_storage_are_bounded() {
    let mut model = NetworkModel::default();
    let mut frame = MonitorFrame::default();
    frame.sampled.insert(CollectorId::NetSockets);
    frame.health[CollectorId::NetSockets.index()] = Health::Ok;
    frame.parts.net_sockets.attribution_interval_ms = Some(5_000);
    frame.parts.net_sockets.physical_known = true;
    frame.parts.net_sockets.attribution = NetAttribution {
        owners: vec![OwnerRates {
            cgroup_id: 42,
            path: Arc::from(&b"/user.slice/app.slice"[..]),
            kind: OwnerKind::App,
            name: Arc::from(&b"editor"[..]),
            rx_bytes: 4_000,
            tx_bytes: 2_000,
        }],
        unattributed_rx: 1_000,
        unattributed_tx: 500,
        truncated: true,
    };
    model.absorb_frame(&frame);
    let view = NetworkView(&model);
    let placed = Board::default().placed(&view, Rect::full(240, 60));
    assert!(placed.iter().any(|panel| panel.id == OWNERS));
    assert!(view.demand(OWNERS).contains(CollectorId::NetSockets));
    let mut surface = Surface::new(240, 60);
    Board::default().paint(&view, &mut surface, Rect::full(240, 60), 0, &[]);
    let rendered = lines(&surface).join("\n");
    assert!(rendered.contains("Network owners"), "snapshot: {rendered}");
    assert!(rendered.contains("partial"), "snapshot: {rendered}");
    assert!(rendered.contains("editor"), "snapshot: {rendered}");
    assert!(rendered.contains("UDP/QUIC"), "snapshot: {rendered}");

    frame.parts.net_sockets.attribution.owners.clear();
    for owner in 0..20_u64 {
        frame.parts.net_sockets.attribution.owners.push(OwnerRates {
            cgroup_id: owner,
            path: Arc::from(&b"/user.slice/app.slice"[..]),
            kind: OwnerKind::App,
            name: Arc::from(&b"changing"[..]),
            rx_bytes: owner + 1,
            tx_bytes: owner + 2,
        });
    }
    model.absorb_frame(&frame);
    let owners_capacity = model.owners.capacity();
    let ring_capacities: Vec<_> = model
        .owners
        .iter()
        .map(|owner| owner.history.values.capacity())
        .collect();
    for tick in 0..1_000_u64 {
        frame.parts.net_sockets.attribution.owners.clear();
        for owner in 0..20_u64 {
            frame.parts.net_sockets.attribution.owners.push(OwnerRates {
                cgroup_id: tick * 20 + owner,
                path: Arc::from(&b"/user.slice/app.slice"[..]),
                kind: OwnerKind::App,
                name: Arc::from(&b"changing"[..]),
                rx_bytes: tick + owner + 1,
                tx_bytes: tick + owner + 2,
            });
        }
        model.absorb_frame(&frame);
        assert!(
            model.owners.len() <= 16,
            "owner slot count {}",
            model.owners.len()
        );
    }
    assert_eq!(
        model.owners.capacity(),
        owners_capacity,
        "owner capacity {}",
        model.owners.capacity()
    );
    assert!(
        model
            .owners
            .iter()
            .all(|owner| owner.history.values.capacity() >= 60)
    );
    assert_eq!(
        model
            .owners
            .iter()
            .map(|owner| owner.history.values.capacity())
            .collect::<Vec<_>>(),
        ring_capacities
    );
}

#[test]
fn owner_history_advances_only_on_a_net_sockets_sample() {
    let mut model = NetworkModel::default();
    let mut frame = MonitorFrame::default();
    frame.health[CollectorId::NetSockets.index()] = Health::Ok;
    frame.parts.net_sockets.attribution_interval_ms = Some(5_000);
    frame.parts.net_sockets.attribution.owners.push(OwnerRates {
        cgroup_id: 9,
        path: Arc::from(&b"/user.slice/app.slice"[..]),
        kind: OwnerKind::App,
        name: Arc::from(&b"sampled"[..]),
        rx_bytes: 1_000,
        tx_bytes: 500,
    });
    model.absorb_frame(&frame);
    assert!(model.owners.is_empty());
    frame.sampled.insert(CollectorId::NetSockets);
    model.absorb_frame(&frame);
    assert_eq!(model.owners[0].history.len, 1);
    model.absorb_frame(&frame);
    assert_eq!(model.owners[0].history.len, 2);
    frame.parts.net_sockets.attribution.owners.clear();
    model.absorb_frame(&frame);
    assert_eq!(model.owners[0].history.len, 3);
    assert_eq!(model.owners[0].history.values[2], 0.0);
}

#[test]
fn owners_panel_shows_warming_and_denied_states_without_changing_placement() {
    let mut model = NetworkModel::default();
    let area = Rect::full(240, 60);
    {
        let view = NetworkView(&model);
        assert!(
            Board::default()
                .placed(&view, area)
                .iter()
                .any(|panel| panel.id == OWNERS)
        );
        let warming_rect = Board::default()
            .placed(&view, area)
            .into_iter()
            .find(|panel| panel.id == OWNERS)
            .expect("owners panel placed")
            .rect;
        let mut warming_surface = Surface::new(240, 60);
        Board::default().paint(&view, &mut warming_surface, area, 0, &[]);
        let warming_lines = lines(&warming_surface);
        let warming_row = &warming_lines[warming_rect.y + 2];
        assert!(warming_row.contains(caps::active_glyphs().ellipsis));
    }

    model.owners_health = Health::Absent(thegn_metrics::collect::health::Absent::NoPermission);
    let view = NetworkView(&model);
    assert!(
        Board::default()
            .placed(&view, area)
            .iter()
            .any(|panel| panel.id == OWNERS)
    );
    assert!(view.demand(OWNERS).is_empty());
    let mut denied_surface = Surface::new(240, 60);
    Board::default().paint(&view, &mut denied_surface, area, 0, &[]);
    assert!(
        lines(&denied_surface)
            .join("\n")
            .contains(caps::glyph(caps::Glyph::Lock))
    );
}

#[test]
fn owners_first_sample_after_open_shows_unprimed_marker_without_rates_or_sparks() {
    let mut model = NetworkModel::default();
    model.owners_health = Health::Ok;
    let mut frame = MonitorFrame::default();
    frame.sampled.insert(CollectorId::NetSockets);
    frame.health[CollectorId::NetSockets.index()] = Health::Ok;
    frame.parts.net_sockets.attribution.owners.push(OwnerRates {
        cgroup_id: 71,
        path: Arc::from(&b"/user.slice/app.slice"[..]),
        kind: OwnerKind::App,
        name: Arc::from(&b"warm-owner"[..]),
        rx_bytes: 0,
        tx_bytes: 0,
    });
    model.absorb_frame(&frame);
    let area = Rect::full(240, 60);
    let view = NetworkView(&model);
    let owners_rect = Board::default()
        .placed(&view, area)
        .into_iter()
        .find(|panel| panel.id == OWNERS)
        .expect("owners panel placed")
        .rect;
    let mut surface = Surface::new(240, 60);
    Board::default().paint(&view, &mut surface, area, 0, &[]);
    let rendered = lines(&surface);
    let body_row = &rendered[owners_rect.y + 2];
    assert!(body_row.contains(caps::active_glyphs().ellipsis));
    assert!(!body_row.contains("warm-owner"));
    assert!(!body_row.contains("0.0"));

    let mut warmed = MonitorFrame::default();
    warmed.sampled.insert(CollectorId::NetSockets);
    warmed.health[CollectorId::NetSockets.index()] = Health::Ok;
    warmed.parts.net_sockets.attribution_interval_ms = Some(5_000);
    warmed
        .parts
        .net_sockets
        .attribution
        .owners
        .push(OwnerRates {
            cgroup_id: 72,
            path: Arc::from(&b"/user.slice/app.slice"[..]),
            kind: OwnerKind::App,
            name: Arc::from(&b"resident"[..]),
            rx_bytes: 5_000,
            tx_bytes: 2_500,
        });
    let mut warmed_model = NetworkModel::default();
    warmed_model.absorb_frame(&warmed);
    let mut baseline = warmed;
    baseline.parts.net_sockets.attribution_interval_ms = None;
    warmed_model.absorb_frame(&baseline);
    let warmed_view = NetworkView(&warmed_model);
    let warmed_rect = Board::default()
        .placed(&warmed_view, area)
        .into_iter()
        .find(|panel| panel.id == OWNERS)
        .expect("owners panel placed")
        .rect;
    let mut baseline_surface = Surface::new(240, 60);
    Board::default().paint(&warmed_view, &mut baseline_surface, area, 0, &[]);
    let baseline_lines = lines(&baseline_surface);
    let row = &baseline_lines[warmed_rect.y + 2];
    assert!(row.contains(caps::active_glyphs().ellipsis));
    let spark_start = warmed_rect.x + warmed_rect.cols - 13;
    let spark_end = warmed_rect.x + warmed_rect.cols - 1;
    assert!(
        row.chars()
            .skip(spark_start)
            .take(spark_end - spark_start)
            .all(|c| c == ' ')
    );
}

fn placed_contains_wifi(view: &NetworkView<'_>, area: Rect) -> bool {
    Board::default()
        .placed(view, area)
        .iter()
        .any(|panel| panel.id == WIFI)
}

#[test]
fn new_owner_takes_a_free_slot_before_evicting_a_resident_idle_owner() {
    fn owner(cgroup_id: u64, name: &[u8]) -> OwnerRates {
        OwnerRates {
            cgroup_id,
            path: Arc::from(&b"/user.slice/app.slice"[..]),
            kind: OwnerKind::App,
            name: Arc::from(name),
            rx_bytes: 1_000,
            tx_bytes: 500,
        }
    }
    let mut model = NetworkModel::default();
    let mut frame = MonitorFrame::default();
    frame.health[CollectorId::NetSockets.index()] = Health::Ok;
    frame.sampled.insert(CollectorId::NetSockets);
    frame.parts.net_sockets.attribution_interval_ms = Some(5_000);
    frame
        .parts
        .net_sockets
        .attribution
        .owners
        .push(owner(9, b"idle-later"));
    model.absorb_frame(&frame);
    model.absorb_frame(&frame);
    // Owner 9 goes quiet (resident, zero-rate) while a new owner appears and
    // the table is far from its cap.
    frame.parts.net_sockets.attribution.owners.clear();
    frame
        .parts
        .net_sockets
        .attribution
        .owners
        .push(owner(11, b"newcomer"));
    model.absorb_frame(&frame);

    let idle = model
        .owners
        .iter()
        .find(|slot| slot.cgroup_id == 9)
        .expect("idle owner keeps its slot while free slots remain");
    assert!(!idle.live);
    assert_eq!(idle.history.len, 3, "two samples plus the zero-rate sample");
    assert!(
        model
            .owners
            .iter()
            .any(|slot| slot.cgroup_id == 11 && slot.live)
    );
    assert_eq!(
        model.owners.len(),
        2,
        "no blank placeholder slot is left behind"
    );
}

#[test]
fn wifi_signal_history_advances_only_on_a_net_wifi_sample() {
    // NetWifi reads every fifth tick; the frames between carry the retained
    // part and must not repeat its signal into the history.
    let mut model = NetworkModel::default();
    let sampled = frame(1, &[1]);
    model.absorb_frame(&sampled);
    let mut retained = sampled.clone();
    retained.sampled = CollectorSet::empty();
    retained.sampled.insert(CollectorId::Netdev);
    for _ in 0..4 {
        model.absorb_frame(&retained);
    }
    assert!(
        model.wifi[0].live,
        "a retained part keeps the interface listed"
    );
    assert_eq!(model.wifi[0].signal.len, 1);
    let mut next_read = sampled.clone();
    next_read.parts.net_wifi.revision += 1;
    model.absorb_frame(&next_read);
    assert_eq!(model.wifi[0].signal.len, 2);
}

#[test]
fn wifi_failed_attempt_retaining_old_part_does_not_duplicate_signal() {
    let mut model = NetworkModel::default();
    let sampled = frame(1, &[1]);
    model.absorb_frame(&sampled);

    // Registry returns the due set even on failure, but restores the successful
    // part, including its revision, so this is not a new Wi-Fi read.
    let mut failed = sampled.clone();
    failed.sampled.insert(CollectorId::NetWifi);
    model.absorb_frame(&failed);

    assert_eq!(model.wifi[0].sample.signal_dbm, Some(-53));
    assert_eq!(model.wifi[0].signal.len, 1);
}

#[test]
fn wifi_success_first_seen_in_a_later_frame_advances_signal_once() {
    let mut model = NetworkModel::default();
    let initial = frame(1, &[1]);
    model.absorb_frame(&initial);

    // A successful revision can be published, replaced by a Netdev-only frame,
    // then first observed by the UI without NetWifi in that frame's sampled set.
    let mut later = initial.clone();
    later.parts.net_wifi.revision += 1;
    later.parts.net_wifi.ifaces[0].signal_dbm = Some(-47);
    later.sampled = CollectorSet::empty();
    later.sampled.insert(CollectorId::Netdev);
    model.absorb_frame(&later);
    model.absorb_frame(&later);

    assert_eq!(model.wifi[0].sample.signal_dbm, Some(-47));
    assert_eq!(model.wifi[0].signal.len, 2);
}
