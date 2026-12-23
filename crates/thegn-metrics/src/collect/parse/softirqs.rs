//! Allocation-free `/proc/softirqs` parser.
use super::{MAX_CPUS, fields, parse_u64};
pub const TYPES: [&[u8]; 10] = [
    b"HI",
    b"TIMER",
    b"NET_TX",
    b"NET_RX",
    b"BLOCK",
    b"IRQ_POLL",
    b"TASKLET",
    b"SCHED",
    b"HRTIMER",
    b"RCU",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftirqTable {
    pub cpu_count: usize,
    pub truncated: bool,
    pub cpu_ids: [u16; MAX_CPUS],
    pub counts: [[u64; MAX_CPUS]; 10],
}
impl Default for SoftirqTable {
    fn default() -> Self {
        Self {
            cpu_count: 0,
            truncated: false,
            cpu_ids: [0; MAX_CPUS],
            counts: [[0; MAX_CPUS]; 10],
        }
    }
}

pub fn parse(bytes: &[u8], out: &mut SoftirqTable) -> bool {
    out.cpu_count = 0;
    out.truncated = false;
    out.counts.iter_mut().for_each(|row| row.fill(0));
    let mut lines = bytes.split(|byte| *byte == b'\n');
    let Some(header) = lines.next() else {
        return false;
    };
    // Every header column is counted so rows from machines with more than
    // `MAX_CPUS` CPUs still validate; only the leading in-model columns are
    // stored, matching the truncation in `/proc/stat` and `/proc/interrupts`.
    let mut columns = 0_usize;
    for field in fields(header) {
        let Some(id) = field.strip_prefix(b"CPU").and_then(parse_u64) else {
            continue;
        };
        if id < MAX_CPUS as u64 && out.cpu_count == columns && out.cpu_count < MAX_CPUS {
            out.cpu_ids[out.cpu_count] = id as u16;
            out.cpu_count += 1;
        } else {
            out.truncated = true;
        }
        columns += 1;
    }
    out.truncated |= columns > MAX_CPUS;
    if out.cpu_count == 0 {
        return false;
    }
    for line in lines {
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let name = trim(&line[..colon]);
        let Some(row) = TYPES.iter().position(|known| *known == name) else {
            continue;
        };
        let mut count = 0;
        for value in fields(&line[colon + 1..]) {
            let Some(value) = parse_u64(value) else {
                return false;
            };
            if count >= columns {
                return false;
            }
            if count < out.cpu_count {
                out.counts[row][count] = value;
            }
            count += 1;
        }
        if count != columns {
            return false;
        }
    }
    true
}

fn trim(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::{SoftirqTable, parse};
    const CAPTURE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/cpu/softirqs_24c.txt"
    ));
    #[test]
    fn parses_real_cpu_columns_and_rejects_short_rows() {
        let mut table = SoftirqTable::default();
        assert!(parse(CAPTURE, &mut table));
        assert_eq!(table.cpu_count, 24);
        assert_eq!(table.cpu_ids[0], 0);
        assert_eq!(table.cpu_ids[23], 23);
        assert_eq!(table.counts[1][0], 15_461_207);
        assert_eq!(table.counts[3][23], 895_249);
        assert!(!parse(b" CPU0 CPU1\n TIMER: 1\n", &mut table));
        assert!(!parse(b" CPU0 CPU1\n TIMER: 1 2 3\n", &mut table));
    }

    #[test]
    fn keeps_in_model_columns_on_machines_with_more_than_max_cpus() {
        let cpus = super::MAX_CPUS + 88;
        let mut text = String::new();
        for cpu in 0..cpus {
            text.push_str(&format!(" CPU{cpu}"));
        }
        text.push_str("\n TIMER:");
        for cpu in 0..cpus {
            text.push_str(&format!(" {}", cpu + 1));
        }
        text.push('\n');
        let mut table = SoftirqTable::default();
        assert!(parse(text.as_bytes(), &mut table));
        assert_eq!(table.cpu_count, super::MAX_CPUS);
        assert_eq!(table.cpu_ids[super::MAX_CPUS - 1], 511);
        assert_eq!(table.counts[1][0], 1);
        assert_eq!(table.counts[1][super::MAX_CPUS - 1], 512);
    }

    #[test]
    fn sparse_high_cpu_id_marks_capture_truncated() {
        let mut table = SoftirqTable::default();
        assert!(parse(b" CPU0 CPU512\nTIMER: 10 100\n", &mut table));
        assert_eq!(table.cpu_count, 1);
        assert_eq!(table.cpu_ids[0], 0);
        assert!(table.truncated);
        assert_eq!(table.counts[1][0], 10);
    }

    #[test]
    fn accepts_counts_above_u32() {
        let mut table = SoftirqTable::default();
        assert!(parse(b" CPU0 CPU1\nTIMER: 4294967296 2\n", &mut table));
        assert_eq!(u128::from(table.counts[1][0]), 4_294_967_296);
        assert_eq!(u128::from(table.counts[1][1]), 2);
    }
}
