//! A single optional return to the upgraded Core after a planned handoff.
use super::*;

const POLL: Duration = Duration::from_secs(30);
const STABLE: Duration = Duration::from_secs(60);
const EXPIRE: Duration = Duration::from_secs(1800);
const COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Window {
    first: Option<Instant>,
    boot: String,
    consecutive: u8,
}
impl Window {
    fn observe(&mut self, now: Instant, boot: &str, here: u32, there: u32) -> bool {
        if boot != self.boot {
            self.first = Some(now);
            self.boot = boot.to_owned();
            self.consecutive = 0;
        }
        if here.saturating_sub(there) > 20 && u64::from(there) * 5 <= u64::from(here) * 4 {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.consecutive = 0;
        }
        self.consecutive >= 3
            && self
                .first
                .is_some_and(|first| now.duration_since(first) >= STABLE)
    }
}

pub(super) struct Return {
    prior: crate::cluster::Identity,
    drain: String,
    started: Instant,
}
impl Return {
    pub(super) fn after(prior: crate::cluster::Identity, offer: &Value) -> Option<Self> {
        Some(Self {
            prior,
            drain: offer["drain_id"].as_str()?.to_owned(),
            started: Instant::now(),
        })
    }

    // Discovery has no connection to detach. An unanswered probe, a missing
    // original slot or a changed boot invalidates the whole series.
    pub(super) async fn watch(
        self,
        network: &Network,
        config: &DeviceConfig,
        current: crate::cluster::Identity,
        cooldown: bool,
    ) -> Option<(Self, Value)> {
        let discovery = config.discovery_url.as_deref()?;
        let mut window = Window::default();
        if cooldown {
            tokio::time::sleep(COOLDOWN).await;
        }
        while self.started.elapsed() < EXPIRE {
            tokio::time::sleep(POLL).await;
            if self.started.elapsed() >= EXPIRE {
                return None;
            }
            let Some((here, there, boot)) = network
                .return_rtt(discovery, &config.token, &current, &self.prior)
                .await
            else {
                window = Window::default();
                continue;
            };
            if window.observe(Instant::now(), &boot, here, there) {
                let offer = json!({"source":current,"drain_id":self.drain,
                    "return_to":{"node_id":self.prior.node_id,"boot_id":boot}});
                return Some((self, offer));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_new_stable_boot_and_three_good_rtts() {
        let start = Instant::now();
        let mut w = Window::default();
        let mut sample = |secs, boot, here, there| {
            w.observe(start + Duration::from_secs(secs), boot, here, there)
        };
        assert!(!sample(0, "a", 100, 70));
        assert!(!sample(10, "a", 100, 70));
        assert!(!sample(20, "a", 100, 70));
        assert!(!sample(60, "a", 100, 80));
        assert!(!sample(90, "a", 200, 170));
        assert!(!sample(120, "a", 200, 160));
        assert!(!sample(150, "a", 100, 70));
        assert!(!sample(180, "b", 100, 70));
        assert!(!sample(210, "b", 100, 70));
        assert!(sample(240, "b", 100, 70));
    }
}
