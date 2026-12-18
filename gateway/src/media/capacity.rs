//! A short-lived authenticated load snapshot guides placement. The actual
//! admission is still atomic at the mixer, and PostgreSQL owns room affinity.
use super::registry::Pool;
use super::{Arc, Duration, Engine, io, timeout};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
    task::JoinSet,
    time::Instant,
};

#[derive(Clone, Copy)]
struct Usage {
    used: u16,
    limit: u16,
}

#[derive(Default)]
pub(super) struct Capacity {
    snapshot: Mutex<Option<(Instant, Vec<Option<Usage>>)>>,
}

// Reuse only within a burst of hot promotions to one specific engine.
// One ordered pipeline per socket. Taking ownership across the await
// prevents cancellation from leaving unread statuses in the pool.
pub(crate) const HOLD_BATCH: usize = 8;
#[derive(Default)]
pub(super) struct HoldLane(Mutex<Option<HoldSession>>);
struct HoldSession {
    stream: super::MediaSocket,
    remaining: u8,
    last: Instant,
}
impl HoldSession {
    async fn request(&mut self, rooms: &[(u16, u8)]) -> io::Result<Vec<u8>> {
        let mut wire = [0; HOLD_BATCH * 3];
        for (out, &(room, seats)) in wire.chunks_exact_mut(3).zip(rooms) {
            let [hi, lo] = room.to_be_bytes();
            out.copy_from_slice(&[hi, lo, seats]);
        }
        let mut codes = vec![0; rooms.len()];
        self.stream.write_all(&wire[..rooms.len() * 3]).await?;
        self.stream.read_exact(&mut codes).await?;
        self.remaining -= rooms.len() as u8;
        self.last = Instant::now();
        Ok(codes)
    }
}
impl HoldLane {
    async fn hold(
        &self,
        open: impl Future<Output = io::Result<super::MediaSocket>>,
        room: u16,
        seats: u8,
    ) -> io::Result<u8> {
        Ok(self.batch(open, &[(room, seats)]).await?[0])
    }
    async fn batch(
        &self,
        open: impl Future<Output = io::Result<super::MediaSocket>>,
        rooms: &[(u16, u8)],
    ) -> io::Result<Vec<u8>> {
        if !(1..=HOLD_BATCH).contains(&rooms.len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut slot = self.0.lock().await;
        if let Some(mut cached) = slot.take()
            && usize::from(cached.remaining) >= rooms.len()
            && cached.last.elapsed() < Duration::from_secs(4)
            && let Ok(codes) = cached.request(rooms).await
        {
            if cached.remaining > 0 {
                *slot = Some(cached);
            }
            return Ok(codes);
        }
        // Repeating a lost response is safe. The mixer reserves a desired
        // total including existing members, never an additional seat count.
        let mut session = HoldSession {
            stream: open.await?,
            remaining: 64,
            last: Instant::now(),
        };
        let codes = session.request(rooms).await?;
        *slot = Some(session);
        Ok(codes)
    }
}

impl Engine {
    // Called only inside the bounded hot-promotion transaction. An
    // incomplete pipeline cannot authorize a route change for any room.
    pub(crate) async fn reserve_batch(
        &self,
        addr: &str,
        index: usize,
        rooms: &[(u16, u8)],
    ) -> io::Result<Vec<u16>> {
        let Some(target) = self.pair.iter().position(|a| a == addr) else {
            return Err(io::Error::other("unknown hot standby"));
        };
        let lanes = &self.holds[target];
        let lane = &lanes[index % lanes.len()];
        match lane.batch(self.open(addr, b"RTMH", 0, 0), rooms).await {
            Ok(codes) => Ok(rooms
                .iter()
                .zip(codes)
                .filter_map(|(&(room, _), code)| (code == 0).then_some(room))
                .collect()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // Mixers predating RTMH only understand a single RTMR.
                let mut accepted = Vec::new();
                for &(room, seats) in rooms {
                    if self.open(addr, b"RTMR", room, seats.into()).await.is_ok() {
                        accepted.push(room);
                    }
                }
                Ok(accepted)
            }
            Err(error) => Err(error),
        }
    }
    async fn probe(&self, address: &str) -> io::Result<Usage> {
        let mut socket = self.open(address, b"RTMS", 0, 0).await?;
        let used = socket.read_u16().await?;
        let limit = socket.read_u16().await?;
        if limit == 0 || used > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad capacity report",
            ));
        }
        Ok(Usage { used, limit })
    }

    pub async fn reserve(&self, addr: &str, room: u16, seats: u64) -> io::Result<()> {
        timeout(Duration::from_millis(700), async {
            if self.hot {
                let index = self
                    .pair
                    .iter()
                    .position(|a| a == addr)
                    .ok_or_else(|| io::Error::other("unknown hot standby"))?;
                let count =
                    u8::try_from(seats).map_err(|_| io::Error::other("invalid room size"))?;
                let lanes = &self.holds[index];
                // Consecutive rooms alternate primaries. Spread even and
                // odd room numbers equally among the control sockets.
                let lane = &lanes[usize::from(room / 2) % lanes.len()];
                match lane.hold(self.open(addr, b"RTMH", 0, 0), room, count).await {
                    Ok(code) => return super::status(code),
                    // Older engines reject unknown magic with status 1.
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                    Err(e) => return Err(e),
                }
            }
            self.open(addr, b"RTMR", room, seats).await.map(drop)
        })
        .await?
    }

    pub fn can_rebalance(&self) -> bool {
        !self.hot && self.groups.is_some() && (self.dynamic() || self.pool().nodes.len() > 1)
    }

    async fn reports(self: &Arc<Self>, pool: &Pool, failed: Option<usize>) -> Vec<Option<Usage>> {
        let mut queries = JoinSet::new();
        let mut reports = vec![None; pool.nodes.len()];
        for index in 0..reports.len() {
            if Some(index) == failed {
                continue;
            }
            let engine = Arc::clone(self);
            let address = pool.nodes[index].address.clone();
            queries.spawn(async move { (index, engine.probe(&address).await) });
        }
        // A failed generation already owns the room lock. Allow at most
        // one audio tick to discriminate between alternate destinations.
        let budget = Duration::from_millis(if failed.is_some() { 20 } else { 250 });
        let _ = timeout(budget, async {
            while let Some(result) = queries.join_next().await {
                if let Ok((index, Ok(usage))) = result {
                    reports[index] = Some(usage);
                }
            }
        })
        .await;
        reports
    }

    pub async fn inventory(self: &Arc<Self>) -> Vec<serde_json::Value> {
        let pool = self.pool();
        self.reports(&pool, None).await.into_iter().zip(&pool.nodes).map(|(report,node)|
            serde_json::json!({"address":node.address,"region":node.region,"healthy":report.is_some(),
                "draining":pool.draining.contains(&node.address),
                "used":report.map(|u|u.used),"capacity":report.map(|u|u.limit)})
        ).collect()
    }
    // Keep the candidate list linear. For each draining node consider the
    // largest local destination first, then a larger remote destination.
    // A recording or a large room on one node must not block other drains.
    pub async fn placements(self: &Arc<Self>, balance: bool) -> Vec<serde_json::Value> {
        let pool = self.pool();
        let mut live: Vec<_> = self
            .reports(&pool, None)
            .await
            .into_iter()
            .zip(&pool.nodes)
            .filter_map(|(r, node)| Some((node, r?)))
            .collect();
        live.sort_by_key(|(_, r)| r.ratio());
        let mut plans = Vec::new();
        let targets: Vec<_> = live
            .iter()
            .copied()
            .filter(|(n, u)| !pool.draining.contains(&n.address) && u.used < u.limit)
            .collect();
        let widest = targets.iter().max_by_key(|(_, u)| u.limit - u.used);
        for &(source, high) in live.iter().rev() {
            if high.used == 0 || !pool.draining.contains(&source.address) {
                continue;
            }
            let nearest = targets
                .iter()
                .filter(|(n, _)| n.region == source.region)
                .max_by_key(|(_, u)| u.limit - u.used);
            let mut best = 0;
            for &(target, low) in [nearest, widest].into_iter().flatten() {
                let free = low.limit - low.used;
                if free <= best {
                    continue;
                }
                best = free;
                plans.push(serde_json::json!({"origin":source.address,"destination":target.address,"seats":free,"draining":true}));
            }
        }
        if balance {
            for &(source, high) in live.iter().rev() {
                if pool.draining.contains(&source.address) {
                    continue;
                }
                let mut best = 0;
                for &(target, low) in &targets {
                    if source.region != target.region {
                        continue;
                    }
                    let max = high.transfer_limit(low);
                    if max > best {
                        plans.push(serde_json::json!({"origin":source.address,"destination":target.address,"seats":max,"draining":false}));
                        best = max;
                        if max >= crate::rooms::MAX_MEMBERS as i64 {
                            break;
                        }
                    }
                }
            }
        }
        plans
    }

    pub(super) async fn rank(
        self: &Arc<Self>,
        pool: &Pool,
        order: &mut Vec<usize>,
        needed: usize,
        failed: Option<usize>,
    ) {
        if order.len() < 2 || self.groups.is_none() {
            return;
        }
        // An admission may already be waiting for the broken node. Do
        // not queue recovery behind it, or probe a two-node pair when
        // there is just one alternative. RTMR still checks every seat.
        let mut snapshot = if failed.is_some() {
            pool.capacity.snapshot.try_lock().ok()
        } else {
            Some(pool.capacity.snapshot.lock().await)
        };
        let partial;
        let reports = match snapshot.as_deref_mut() {
            Some(Some((at, reports))) if at.elapsed() < Duration::from_millis(500) => &*reports,
            Some(cache) if failed.is_none() => {
                let reports = self.reports(pool, None).await;
                &cache.insert((Instant::now(), reports)).1
            }
            cache => {
                // A partial probe must never replace a complete inventory.
                partial = if cache.is_some()
                    && order.iter().filter(|&&i| Some(i) != failed).count() > 1
                {
                    self.reports(pool, failed).await
                } else {
                    vec![None; pool.nodes.len()]
                };
                &partial
            }
        };
        prioritize(order, reports, needed, failed);
        if !self.registry.region.is_empty() {
            order.sort_by_key(|&i| {
                (
                    Some(i) == failed,
                    reports[i].is_none_or(|r| r.used >= r.limit),
                    pool.nodes[i].region != self.registry.region,
                )
            });
        }
    }

    pub(super) fn record_admission(&self, pool: &Pool, index: usize) {
        if let Ok(mut state) = pool.capacity.snapshot.try_lock()
            && let Some((_, reports)) = state.as_mut()
            && let Some(report) = &mut reports[index]
        {
            report.used = report.used.saturating_add(1).min(report.limit);
        }
    }
}

impl Usage {
    fn ratio(self) -> u32 {
        u32::from(self.used) * 1_000_000 / u32::from(self.limit)
    }

    // Aim for equal utilization, leaving the destination at least ten
    // percentage points below the original peak even for small nodes.
    fn transfer_limit(self, other: Usage) -> i64 {
        if self.ratio() < 750_000 || self.ratio() < other.ratio() + 250_000 {
            return 0;
        }
        let (a, b) = (i64::from(self.limit), i64::from(other.limit));
        let (x, y) = (i64::from(self.used), i64::from(other.used));
        let balanced = (x * b - y * a + (a + b) / 2) / (a + b);
        let headroom = ((10 * x - a) * b) / (10 * a) - y;
        balanced.min(headroom)
    }
}

fn prioritize(
    order: &mut Vec<usize>,
    reports: &[Option<Usage>],
    needed: usize,
    failed: Option<usize>,
) {
    // Retain the room hash as a deterministic tie-breaker. Avoid placing the
    // first member of a migration on a node known to lack remaining seats.
    if needed > 1 {
        order.retain(|&i| reports[i].is_none_or(|r| usize::from(r.limit - r.used) >= needed));
    }
    order.sort_by_key(|&i| {
        let load = reports[i].map_or(u32::MAX, Usage::ratio);
        (Some(i) == failed, load)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pipeline_writes_every_room_before_waiting_and_discards_partial_replies() {
        let lane = HoldLane::default();
        let (client, mut peer) = tokio::io::duplex(64);
        let requests = [(0x1234, 1), (0x4321, 8), (2, 9)];
        let exchange = lane.batch(
            async { Ok(Box::new(client) as super::super::MediaSocket) },
            &requests,
        );
        let engine = async {
            let mut data = [0; 9];
            peer.read_exact(&mut data).await.unwrap();
            assert_eq!(data, [0x12, 0x34, 1, 0x43, 0x21, 8, 0, 2, 9]);
            peer.write_u8(0).await.unwrap();
            tokio::task::yield_now().await;
            peer.write_all(&[3, 0]).await.unwrap();
        };
        let (codes, _) = timeout(Duration::from_secs(1), async {
            tokio::join!(exchange, engine)
        })
        .await
        .unwrap();
        assert_eq!(codes.unwrap(), [0, 3, 0]);
        peer.write_all(&[0, 3]).await.unwrap();
        assert!(
            timeout(
                Duration::from_millis(10),
                lane.batch(std::future::pending(), &requests)
            )
            .await
            .is_err()
        );
        let mut data = [0; 9];
        peer.read_exact(&mut data).await.unwrap();
        assert_eq!(peer.read(&mut data).await.unwrap(), 0);
    }
    #[tokio::test]
    async fn a_pipeline_cannot_straddle_the_engine_request_budget() {
        let lane = HoldLane::default();
        let (client, mut peer) = tokio::io::duplex(64);
        let (fresh, mut next) = tokio::io::duplex(64);
        *lane.0.lock().await = Some(HoldSession {
            stream: Box::new(client),
            remaining: 7,
            last: Instant::now(),
        });
        next.write_all(&[0; 8]).await.unwrap();
        let codes = lane
            .batch(
                async { Ok(Box::new(fresh) as super::super::MediaSocket) },
                &[(17, 2); 8],
            )
            .await
            .unwrap();
        assert_eq!(codes, [0; 8]);
        let mut data = [0; 24];
        assert_eq!(peer.read(&mut data).await.unwrap(), 0);
        next.read_exact(&mut data).await.unwrap();
        assert!(data.chunks_exact(3).all(|r| r == [0, 17, 2]));
        assert_eq!(lane.0.lock().await.as_ref().unwrap().remaining, 56);
    }

    #[tokio::test]
    async fn holds_reuse_authentication_but_never_a_cancelled_reply() {
        let lane = HoldLane::default();
        let (client, mut engine) = tokio::io::duplex(32);
        engine.write_all(&[3, 0]).await.unwrap();
        assert_eq!(
            lane.hold(
                async { Ok(Box::new(client) as super::super::MediaSocket) },
                0x1ff,
                4
            )
            .await
            .unwrap(),
            3
        );
        assert_eq!(lane.hold(std::future::pending(), 8, 7).await.unwrap(), 0);
        let cancelled = timeout(
            Duration::from_millis(5),
            lane.hold(std::future::pending(), 2, 3),
        )
        .await;
        assert!(cancelled.is_err());
        let mut bytes = [0; 9];
        engine.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [1, 255, 4, 0, 8, 7, 0, 2, 3]);
        assert_eq!(engine.read(&mut bytes).await.unwrap(), 0);
        let (fresh, mut peer) = tokio::io::duplex(16);
        peer.write_u8(0).await.unwrap();
        assert_eq!(
            lane.hold(
                async { Ok(Box::new(fresh) as super::super::MediaSocket) },
                25,
                10
            )
            .await
            .unwrap(),
            0
        );
        peer.read_exact(&mut bytes[..3]).await.unwrap();
        assert_eq!(bytes[..3], [0, 25, 10]);
    }

    #[test]
    fn move_only_when_the_projected_peak_decreases() {
        let usage = |used, limit| Usage { used, limit };
        assert_eq!(usage(4, 4).transfer_limit(usage(0, 4)), 2);
        assert_eq!(usage(15, 20).transfer_limit(usage(0, 10)), 5);
        assert_eq!(usage(4, 4).transfer_limit(usage(0, 1)), 0);
        assert_eq!(usage(7, 10).transfer_limit(usage(0, 10)), 0);
        assert_eq!(usage(8, 10).transfer_limit(usage(6, 10)), 0);
    }
    #[test]
    fn leave_partial_capacity_for_smaller_rooms_and_prefer_healthy_standbys() {
        let reports =
            [(0, 1), (3, 4), (60, 100), (0, 100)].map(|(used, limit)| Some(Usage { used, limit }));
        let mut order = vec![0, 1, 2, 3];
        prioritize(&mut order, &reports, 2, Some(3));
        assert_eq!(order, [2, 3]);
        let mut order = vec![3, 2, 1, 0];
        prioritize(&mut order, &reports, 1, None);
        assert_eq!(order, [3, 0, 2, 1]);
    }
}
