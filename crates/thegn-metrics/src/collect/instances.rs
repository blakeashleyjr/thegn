//! Bounded stable ids for metric instances.
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceId(pub u16);
impl InstanceId {
    pub const OTHER: Self = Self(u16::MAX);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Core,
    Iface,
    BlockDev,
    Sensor,
    Gpu,
    Container,
}
impl Family {
    pub const fn cap(self) -> usize {
        match self {
            Self::Core => 512,
            Self::Iface => 32,
            Self::BlockDev => 64,
            Self::Sensor => 128,
            Self::Gpu => 8,
            Self::Container => 64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interned {
    Id(InstanceId),
    Other,
}

#[derive(Debug, Clone)]
struct Entry {
    id: InstanceId,
    live: bool,
    retired_at: u64,
}

#[derive(Debug)]
pub struct Interner {
    family: Family,
    entries: HashMap<String, Entry>,
    by_id: Vec<Option<String>>,
    clock: u64,
    live: usize,
    truncated: bool,
}
impl Interner {
    pub fn new(family: Family) -> Self {
        Self {
            family,
            entries: HashMap::new(),
            by_id: Vec::new(),
            clock: 0,
            live: 0,
            truncated: false,
        }
    }
    pub fn intern(&mut self, key: &str) -> Interned {
        if let Some(entry) = self.entries.get_mut(key) {
            if entry.live {
                return Interned::Id(entry.id);
            }
            if self.live >= self.family.cap() {
                self.truncated = true;
                return Interned::Other;
            }
            entry.live = true;
            let id = entry.id;
            self.live += 1;
            return Interned::Id(id);
        }
        let id = if self.by_id.len() < self.family.cap() {
            let Ok(id) = u16::try_from(self.by_id.len()) else {
                self.truncated = true;
                return Interned::Other;
            };
            if id == InstanceId::OTHER.0 {
                self.truncated = true;
                return Interned::Other;
            }
            InstanceId(id)
        } else {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| !entry.live)
                .min_by_key(|(_, entry)| entry.retired_at)
                .map(|(key, entry)| (key.clone(), entry.id));
            if let Some((old_key, id)) = oldest {
                self.entries.remove(&old_key);
                id
            } else {
                self.truncated = true;
                return Interned::Other;
            }
        };
        if usize::from(id.0) == self.by_id.len() {
            self.by_id.push(Some(key.to_owned()));
        } else if let Some(slot) = self.by_id.get_mut(usize::from(id.0)) {
            *slot = Some(key.to_owned());
        }
        self.entries.insert(
            key.to_owned(),
            Entry {
                id,
                live: true,
                retired_at: 0,
            },
        );
        self.live += 1;
        Interned::Id(id)
    }
    pub fn retire(&mut self, id: InstanceId) {
        self.clock = self.clock.saturating_add(1);
        if let Some(key) = self.by_id.get(usize::from(id.0)).and_then(Option::as_deref)
            && let Some(entry) = self.entries.get_mut(key)
        {
            if entry.live {
                self.live = self.live.saturating_sub(1);
            }
            entry.live = false;
            entry.retired_at = self.clock;
        }
    }
    pub fn truncated(&self) -> bool {
        self.truncated
    }
    pub fn live(&self) -> usize {
        self.live
    }
    pub fn key(&self, id: InstanceId) -> Option<&str> {
        self.by_id.get(usize::from(id.0)).and_then(Option::as_deref)
    }
}

#[cfg(test)]
mod tests {
    use super::{Family, InstanceId, Interned, Interner};
    #[test]
    fn ids_are_dense_stable_and_capacity_is_bounded() {
        let mut interner = Interner::new(Family::Gpu);
        let ids: Vec<_> = (0..8)
            .map(|n| interner.intern(&format!("gpu{n}")))
            .collect();
        assert_eq!(ids[0], Interned::Id(InstanceId(0)));
        assert_eq!(interner.intern("gpu0"), ids[0]);
        assert_eq!(interner.intern("overflow"), Interned::Other);
        assert!(interner.truncated());
    }
    #[test]
    fn retired_key_resumes_and_dormant_slot_is_reused_at_capacity() {
        let mut interner = Interner::new(Family::Gpu);
        let first = interner.intern("a");
        let Interned::Id(first_id) = first else {
            panic!()
        };
        interner.intern("b");
        interner.retire(first_id);
        assert_eq!(interner.intern("a"), first);
        interner.retire(first_id);
        for key in ["c", "d", "e", "f", "g", "h"] {
            let Interned::Id(id) = interner.intern(key) else {
                panic!()
            };
            assert!(usize::from(id.0) < Family::Gpu.cap());
        }
        assert_eq!(interner.live(), Family::Gpu.cap() - 1);
        let Interned::Id(new_id) = interner.intern("new") else {
            panic!()
        };
        assert_eq!(new_id, first_id);
        assert!(usize::from(new_id.0) < Family::Gpu.cap());
        assert_eq!(interner.key(first_id), Some("new"));
        assert_eq!(interner.live(), Family::Gpu.cap());
    }

    #[test]
    fn repeated_intern_hits_do_not_rescan_all_entries() {
        let mut interner = Interner::new(Family::Core);
        let keys: Vec<_> = (0..Family::Core.cap())
            .map(|index| format!("core{index}"))
            .collect();
        for key in &keys {
            assert!(matches!(interner.intern(key), Interned::Id(_)));
        }
        let started = std::time::Instant::now();
        for _ in 0..1_000_000 {
            assert_eq!(interner.intern(&keys[0]), Interned::Id(InstanceId(0)));
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "repeated intern hits took {elapsed:?}"
        );
        assert_eq!(interner.live(), Family::Core.cap());
    }

    #[test]
    fn repeated_retire_and_reactivate_keeps_cached_live_count_and_ids() {
        let mut interner = Interner::new(Family::Gpu);
        let cap = Family::Gpu.cap();
        let keys: Vec<_> = (0..cap).map(|index| format!("gpu{index}")).collect();
        let ids: Vec<_> = keys
            .iter()
            .map(|key| match interner.intern(key) {
                Interned::Id(id) => id,
                Interned::Other => panic!("unexpected truncation"),
            })
            .collect();
        assert_eq!(interner.live(), cap);
        for _ in 0..100 {
            for (key, id) in keys.iter().zip(&ids) {
                interner.retire(*id);
                assert_eq!(interner.live(), cap - 1);
                assert_eq!(interner.intern(key), Interned::Id(*id));
                assert_eq!(interner.live(), cap);
            }
            for id in &ids {
                interner.retire(*id);
            }
            assert_eq!(interner.live(), 0);
            for (key, id) in keys.iter().zip(&ids) {
                assert_eq!(interner.intern(key), Interned::Id(*id));
            }
            assert_eq!(interner.live(), cap);
            assert!(!interner.truncated());
        }
    }

    #[test]
    fn churn_reuses_bounded_ids_without_truncating_while_slots_are_dormant() {
        let mut interner = Interner::new(Family::Gpu);
        let cap = Family::Gpu.cap();
        for n in 0..10 * cap {
            let Interned::Id(id) = interner.intern(&format!("gpu{n}")) else {
                panic!()
            };
            assert!(usize::from(id.0) < cap);
            assert!(interner.live() < cap);
            interner.retire(id);
            assert!(interner.by_id.len() <= cap);
        }
        assert!(!interner.truncated());
    }

    #[test]
    fn cap_reuses_the_oldest_retired_id_first() {
        let mut interner = Interner::new(Family::Gpu);
        let Interned::Id(a) = interner.intern("a") else {
            panic!()
        };
        let Interned::Id(b) = interner.intern("b") else {
            panic!()
        };
        interner.retire(a);
        interner.retire(b);
        for key in ["c", "d", "e", "f", "g", "h"] {
            assert!(matches!(interner.intern(key), Interned::Id(_)));
        }
        assert_eq!(interner.live(), 6);
        assert_eq!(interner.intern("k"), Interned::Id(a));
        assert_eq!(interner.intern("l"), Interned::Id(b));
        assert!(usize::from(a.0) < Family::Gpu.cap());
        assert!(usize::from(b.0) < Family::Gpu.cap());
    }
}
