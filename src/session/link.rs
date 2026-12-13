//! Check connectivity after a scheduling gap or Windows interface change.
//! A change only requests a fresh ping. It is never evidence of a broken socket.
use std::time::{Duration, SystemTime};

#[cfg(windows)]
fn addresses() -> Option<Vec<(u32, u32)>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE,
    };
    // The table contains a DWORD count followed by DWORD-aligned rows.
    let mut words = [0u32; 2048];
    let mut len = std::mem::size_of_val(&words) as u32;
    let table = words.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
    // SAFETY: the buffer is DWORD aligned, initialized, and sized in bytes.
    if unsafe { GetIpAddrTable(table, &mut len, 1) } != 0 {
        return None;
    }
    let n = words[0] as usize;
    let stride = std::mem::size_of::<MIB_IPADDRROW_XP>() / 4;
    if n > (words.len() - 1) / stride {
        return None;
    }
    Some(
        words[1..]
            .chunks_exact(stride)
            .take(n)
            .map(|row| (row[0], row[1]))
            .collect(),
    )
}

#[cfg(not(windows))]
fn addresses() -> Option<Vec<(u32, u32)>> {
    None
}

pub(super) struct Link {
    last: SystemTime,
    ips: Option<Vec<(u32, u32)>>,
}
impl Link {
    pub fn new() -> Self {
        Self {
            last: SystemTime::now(),
            ips: addresses(),
        }
    }
    pub fn changed(&mut self) -> bool {
        let now = SystemTime::now();
        let gap = now.duration_since(self.last).unwrap_or_default();
        self.last = now;
        let changed = addresses().is_some_and(|ips| {
            self.ips
                .replace(ips)
                .is_some_and(|prev| self.ips.as_ref() != Some(&prev))
        });
        changed || gap >= Duration::from_secs(6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scheduling_gap_triggers_only_once() {
        let mut link = Link::new();
        link.last -= Duration::from_secs(12);
        assert!(link.changed());
        assert!(!link.changed());
    }
}
