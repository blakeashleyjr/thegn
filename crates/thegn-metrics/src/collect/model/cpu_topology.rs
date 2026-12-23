//! Static CPU package, cache, and core classification facts.

use super::super::policy::cpu_topology::CoreType;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CpuTopologyEntry {
    pub id: u16,
    pub package: Option<u16>,
    pub die: Option<u16>,
    pub core: Option<u16>,
    pub core_type: CoreType,
    pub online: bool,
    pub siblings: Vec<u16>,
}

impl Clone for CpuTopologyEntry {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            package: self.package,
            die: self.die,
            core: self.core,
            core_type: self.core_type,
            online: self.online,
            siblings: self.siblings.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.id = source.id;
        self.package = source.package;
        self.die = source.die;
        self.core = source.core;
        self.core_type = source.core_type;
        self.online = source.online;
        self.siblings.clone_from(&source.siblings);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CpuTopologyPart {
    pub cpus: Vec<CpuTopologyEntry>,
    pub packages: Vec<Vec<u16>>,
    pub dies: Vec<Vec<u16>>,
    pub l3_groups: Vec<Vec<u16>>,
    pub effective_cpus: usize,
}

impl Clone for CpuTopologyPart {
    fn clone(&self) -> Self {
        Self {
            cpus: self.cpus.clone(),
            packages: self.packages.clone(),
            dies: self.dies.clone(),
            l3_groups: self.l3_groups.clone(),
            effective_cpus: self.effective_cpus,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.cpus.clone_from(&source.cpus);
        self.packages.clone_from(&source.packages);
        self.dies.clone_from(&source.dies);
        self.l3_groups.clone_from(&source.l3_groups);
        self.effective_cpus = source.effective_cpus;
    }
}

impl crate::collect::frame::Part for CpuTopologyPart {
    fn clear(&mut self) {
        self.cpus.clear();
        self.packages.clear();
        self.dies.clear();
        self.l3_groups.clear();
        self.effective_cpus = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuTopologyEntry, CpuTopologyPart};

    #[test]
    fn clone_from_reuses_entry_group_and_sibling_capacities() {
        let source = CpuTopologyPart {
            cpus: vec![CpuTopologyEntry {
                id: 0,
                package: Some(0),
                die: Some(0),
                core: Some(0),
                online: true,
                siblings: vec![0, 1],
                ..CpuTopologyEntry::default()
            }],
            packages: vec![vec![0, 1]],
            dies: vec![vec![0, 1]],
            l3_groups: vec![vec![0, 1]],
            effective_cpus: 2,
        };
        let mut destination = source.clone();
        destination.cpus.reserve(8);
        destination.cpus[0].siblings.reserve(8);
        destination.packages.reserve(8);
        destination.packages[0].reserve(8);
        destination.dies.reserve(8);
        destination.dies[0].reserve(8);
        destination.l3_groups.reserve(8);
        destination.l3_groups[0].reserve(8);
        let cpus_capacity = destination.cpus.capacity();
        let siblings_capacity = destination.cpus[0].siblings.capacity();
        let packages_capacity = destination.packages.capacity();
        let package_capacity = destination.packages[0].capacity();
        let dies_capacity = destination.dies.capacity();
        let die_capacity = destination.dies[0].capacity();
        let l3_capacity = destination.l3_groups.capacity();
        let l3_group_capacity = destination.l3_groups[0].capacity();
        destination.clone_from(&source);
        assert_eq!(destination, source);
        assert_eq!(destination.cpus.capacity(), cpus_capacity);
        assert_eq!(destination.cpus[0].siblings.capacity(), siblings_capacity);
        assert_eq!(destination.packages.capacity(), packages_capacity);
        assert_eq!(destination.packages[0].capacity(), package_capacity);
        assert_eq!(destination.dies.capacity(), dies_capacity);
        assert_eq!(destination.dies[0].capacity(), die_capacity);
        assert_eq!(destination.l3_groups.capacity(), l3_capacity);
        assert_eq!(destination.l3_groups[0].capacity(), l3_group_capacity);
    }
}
