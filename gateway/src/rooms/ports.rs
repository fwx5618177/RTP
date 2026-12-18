//! Both indices share the gateway's port lock. A route notification should
//! visit only the local members of that room, even during a mass failover.
use super::Port;
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub(super) struct Ports {
    members: HashMap<i64, Arc<Port>>,
    rooms: HashMap<u16, Vec<i64>>,
}

impl Ports {
    pub fn members(&self) -> &HashMap<i64, Arc<Port>> {
        &self.members
    }

    pub fn get(&self, id: &i64) -> Option<&Arc<Port>> {
        self.members.get(id)
    }

    pub fn in_room(&self, room: u16) -> impl Iterator<Item = (&i64, &Arc<Port>)> {
        self.rooms
            .get(&room)
            .into_iter()
            .flatten()
            .map(|id| (id, &self.members[id]))
    }

    pub fn insert(&mut self, id: i64, port: Arc<Port>) {
        let room = port.room;
        if let Some(old) = self.members.insert(id, port) {
            if room == old.room {
                return;
            }
            self.unlink(old.room, &id);
        }
        self.rooms.entry(room).or_default().push(id);
    }

    pub fn remove(&mut self, id: &i64) {
        if let Some(port) = self.members.remove(id) {
            self.unlink(port.room, id);
        }
    }

    fn unlink(&mut self, room: u16, id: &i64) {
        if let Some(ids) = self.rooms.get_mut(&room) {
            ids.retain(|member| member != id);
            if ids.is_empty() {
                self.rooms.remove(&room);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Format;

    #[test]
    fn room_lookup_tracks_replacement_and_final_departure() {
        let mut ports = Ports::default();
        let add = |ports: &mut Ports, id, room| {
            ports.insert(id, Arc::new(Port::new(room, Format::Phone, false)));
        };
        for id in 1..=100 {
            add(&mut ports, id, 12);
        }
        let old = ports.get(&50).unwrap().clone();
        add(&mut ports, 50, 13);
        add(&mut ports, 50, 13);
        assert_eq!(ports.members().len(), 100);
        assert_eq!(ports.in_room(12).count(), 99);
        assert!(ports.in_room(12).all(|(id, p)| *id != 50 && p.room == 12));
        assert_eq!(ports.in_room(13).count(), 1);
        let (id, port) = ports.in_room(13).next().unwrap();
        assert_eq!(*id, 50);
        assert!(Arc::ptr_eq(port, ports.get(id).unwrap()));
        assert!(!Arc::ptr_eq(port, &old));
        for id in 1..=100 {
            ports.remove(&id);
        }
        ports.remove(&50);
        assert!(ports.rooms.is_empty() && ports.members().is_empty());
    }
}
