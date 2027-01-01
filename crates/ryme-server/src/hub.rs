use std::collections::HashMap;
use std::time::{Duration, Instant};

#[cfg(test)]
use ryme_proto::voice_ok;
use ryme_proto::{ClientMsg, Member, ServerMsg};

/// How long a verified member can re-enter a locked server after the connection
/// drops. A kick, a ban, or an explicit logout removes the grant. The client
/// tries for about two minutes, and the grant has to last longer.
const RECONNECT_GRANT: Duration = Duration::from_secs(240);
const MAX_GRANTS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub user_id: Option<u32>,
    /// Previous session this hello took the place of. The connection for that
    /// id has to be closed; removing the roster entry is not enough.
    pub replace: Option<u32>,
    pub to_self: Vec<ServerMsg>,
    pub to_others: Vec<(u32, ServerMsg)>,
}

pub const MAX_PEOPLE: usize = 32;
pub const MAX_ROOMS: usize = 16;

/// Card, current ticket, ticket from before the welcome, and time left.
pub type HeldSeat = (u64, [u8; 32], Option<[u8; 32]>, Duration);

struct User {
    name: String,
    channel: Option<String>,
    muted: bool,
    deafened: bool,
    card: u64,
    resume: [u8; 32],
    /// The ticket this member came in with. It stays good until the member has
    /// answered the welcome, which may have been lost on the way.
    prior: Option<[u8; 32]>,
}

struct Said {
    card: u64,
    name: String,
    text: String,
}

struct Grant {
    card: u64,
    resume: [u8; 32],
    prior: Option<[u8; 32]>,
    until: Instant,
}

/// Whether `shown` is the ticket, or the one before it that is still good.
fn fits(resume: &[u8; 32], prior: &Option<[u8; 32]>, shown: &[u8; 32]) -> bool {
    crate::identity::same(resume, shown)
        || prior
            .as_ref()
            .is_some_and(|prior| crate::identity::same(prior, shown))
}

pub struct Hub {
    next_id: u32,
    users: HashMap<u32, User>,
    channels: Vec<String>,
    /// Lines for each channel. Kept while anyone is connected, then dropped.
    chat: HashMap<String, Vec<Said>>,
    pass: [u8; 32],
    locked: bool,
    banned: std::collections::HashSet<u64>,
    grants: Vec<Grant>,
}

impl Hub {
    pub fn new(pass: [u8; 32]) -> Self {
        Self {
            next_id: 1,
            users: HashMap::new(),
            channels: vec!["Lobby".to_string()],
            chat: HashMap::new(),
            pass,
            locked: false,
            banned: std::collections::HashSet::new(),
            grants: Vec::new(),
        }
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    pub fn set_pass(&mut self, pass: [u8; 32]) {
        self.pass = pass;
    }

    pub fn has_user(&self, id: u32) -> bool {
        self.users.contains_key(&id)
    }

    /// The member has read the welcome, so the ticket from before is used up.
    pub fn confirm(&mut self, id: u32) {
        if let Some(user) = self.users.get_mut(&id) {
            user.prior = None;
        }
    }

    /// Cards and tickets that may re-enter a locked server, and how long each
    /// one still has. Live members are included so a restart, which drops every
    /// connection, still knows them.
    pub fn held_seats(&mut self) -> Vec<HeldSeat> {
        let now = Instant::now();
        self.grants.retain(|grant| grant.until > now);
        let mut seats = Vec::with_capacity(self.users.len() + self.grants.len());
        for user in self.users.values() {
            seats.push((user.card, user.resume, user.prior, RECONNECT_GRANT));
        }
        for grant in &self.grants {
            seats.push((
                grant.card,
                grant.resume,
                grant.prior,
                grant.until.saturating_duration_since(now),
            ));
        }
        seats
    }

    /// After a restart the room is empty. These tickets are the people who
    /// were in it, or who still had a reconnect grant. `left` is what remains
    /// of that grant. An expired ticket is ignored.
    pub fn restore_seat(
        &mut self,
        card: u64,
        resume: [u8; 32],
        prior: Option<[u8; 32]>,
        left: Duration,
    ) {
        if card == 0 || resume == [0; 32] || self.banned.contains(&card) || left.is_zero() {
            return;
        }
        let left = left.min(RECONNECT_GRANT);
        let now = Instant::now();
        self.grants.retain(|grant| grant.until > now);
        if self
            .grants
            .iter()
            .any(|grant| grant.card == card && crate::identity::same(&grant.resume, &resume))
        {
            return;
        }
        self.grants.push(Grant {
            card,
            resume,
            prior,
            until: now + left,
        });
        if self.grants.len() > MAX_GRANTS {
            let extra = self.grants.len() - MAX_GRANTS;
            self.grants.drain(..extra);
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn room_count(&self) -> usize {
        self.channels.len()
    }

    pub fn user_count(&self) -> usize {
        self.users.len()
    }

    /// Id, name, and room. The card and the resume secret stay off this list.
    pub fn roster(&self) -> Vec<(u32, String, String)> {
        let mut rows: Vec<_> = self
            .users
            .iter()
            .map(|(id, user)| {
                let room = user.channel.clone().unwrap_or_else(|| "-".into());
                (*id, user.name.replace(['\t', '\n', '\r'], " "), room)
            })
            .collect();
        rows.sort_by_key(|row| row.0);
        rows
    }

    /// A card is supplied by the client. Banning it blocks that value. It does
    /// not prove who is holding the install, and a different card is a different
    /// value. Replacing a live seat requires the resume secret.
    pub fn ban(&mut self, card: u64) {
        if card != 0 {
            self.banned.insert(card);
            self.grants.retain(|grant| grant.card != card);
        }
    }

    pub fn unban(&mut self, card: u64) {
        self.banned.remove(&card);
    }

    pub fn cards(&self) -> Vec<(u32, u64)> {
        self.users
            .iter()
            .map(|(id, user)| (*id, user.card))
            .collect()
    }

    pub fn banned_cards(&self) -> Vec<u64> {
        let mut cards: Vec<u64> = self.banned.iter().copied().collect();
        cards.sort_unstable();
        cards
    }

    /// Replace the room list. A fresh server uses this instead of Lobby.
    pub fn replace_rooms(&mut self, rooms: Vec<String>) {
        let mut clean = Vec::new();
        for name in rooms {
            let Ok(name) = ryme_proto::clean_label(&name, ryme_proto::MAX_CHANNEL) else {
                continue;
            };
            if clean.iter().any(|room| room == &name) {
                continue;
            }
            clean.push(name);
            if clean.len() >= MAX_ROOMS {
                break;
            }
        }
        if !clean.is_empty() {
            self.channels = clean;
        }
    }

    /// The host decides which rooms exist. A join cannot invent one.
    pub fn allow(&mut self, name: &str) {
        let Ok(name) = ryme_proto::clean_label(name, ryme_proto::MAX_CHANNEL) else {
            return;
        };
        if self.channels.iter().any(|room| room == &name) {
            return;
        }
        if self.channels.len() >= MAX_ROOMS {
            return;
        }
        self.channels.push(name);
    }

    pub fn handle(&mut self, user: Option<u32>, msg: ClientMsg) -> Step {
        match msg {
            ClientMsg::Hello {
                name,
                card,
                pass,
                resume,
            } => self.hello(user, name, card, pass, resume),
            ClientMsg::Join { channel } => self.join(user, channel),
            ClientMsg::Leave => self.leave(user),
            ClientMsg::Chat { text } => self.chat(user, text),
            ClientMsg::Mute { muted } => self.mute(user, muted),
            ClientMsg::Deafen { deafened } => self.deafen(user, deafened),
            ClientMsg::Ping { .. } | ClientMsg::Probe { .. } => Step {
                user_id: user,
                replace: None,
                to_self: Vec::new(),
                to_others: Vec::new(),
            },
            ClientMsg::Logout => {
                let to_others = user.map(|id| self.forget(id)).unwrap_or_default();
                Step {
                    user_id: user,
                    replace: None,
                    to_self: vec![ServerMsg::Left],
                    to_others,
                }
            }
        }
    }

    pub fn admits(&self, pass: &[u8; 32]) -> bool {
        crate::identity::same(pass, &self.pass)
    }

    /// Who else should receive this datagram. Invalid, muted, or idle packets go nowhere.
    #[cfg(test)]
    pub fn voice_targets(&self, from: u32, packet: &[u8]) -> Vec<u32> {
        if !voice_ok(packet) {
            return Vec::new();
        }
        let Some(user) = self.users.get(&from) else {
            return Vec::new();
        };
        if user.muted {
            return Vec::new();
        }
        let Some(channel) = user.channel.as_deref() else {
            return Vec::new();
        };
        let mut targets: Vec<u32> = self
            .users
            .iter()
            .filter(|(id, other)| {
                **id != from && !other.deafened && other.channel.as_deref() == Some(channel)
            })
            .map(|(id, _)| *id)
            .collect();
        targets.sort_unstable();
        targets
    }

    /// Snapshot of `(speaker_id, recipient_ids)` for every unmuted user in a
    /// channel who has at least one non-deafened peer in the same channel.
    pub(crate) fn voice_route_map(&self) -> HashMap<u32, Vec<u32>> {
        let mut by_channel: HashMap<&str, Vec<(u32, bool, bool)>> = HashMap::new();
        for (&id, user) in &self.users {
            if let Some(channel) = user.channel.as_deref() {
                by_channel
                    .entry(channel)
                    .or_default()
                    .push((id, user.muted, user.deafened));
            }
        }
        let mut routes = HashMap::new();
        for members in by_channel.values_mut() {
            members.sort_unstable_by_key(|(id, _, _)| *id);
            for &(speaker_id, muted, _) in members.iter() {
                if muted {
                    continue;
                }
                let targets: Vec<u32> = members
                    .iter()
                    .filter(|&&(peer_id, _, deafened)| peer_id != speaker_id && !deafened)
                    .map(|&(peer_id, _, _)| peer_id)
                    .collect();
                if !targets.is_empty() {
                    routes.insert(speaker_id, targets);
                }
            }
        }
        routes
    }

    pub fn disconnect(&mut self, id: u32) -> Vec<(u32, ServerMsg)> {
        let gone = self.remove_user(id, true);
        if self.users.is_empty() {
            self.chat.clear();
        }
        gone
    }

    /// Drop a member and do not leave a reconnect grant. Kick, ban, logout,
    /// and an authenticated replacement use this.
    pub fn forget(&mut self, id: u32) -> Vec<(u32, ServerMsg)> {
        let gone = self.remove_user(id, false);
        if self.users.is_empty() {
            self.chat.clear();
        }
        gone
    }

    fn remove_user(&mut self, id: u32, grant: bool) -> Vec<(u32, ServerMsg)> {
        let Some(user) = self.users.remove(&id) else {
            return Vec::new();
        };
        let now = Instant::now();
        self.grants.retain(|held| held.until > now);
        if grant && user.resume != [0; 32] {
            self.grants.push(Grant {
                card: user.card,
                resume: user.resume,
                prior: user.prior,
                until: now + RECONNECT_GRANT,
            });
            if self.grants.len() > MAX_GRANTS {
                let extra = self.grants.len() - MAX_GRANTS;
                self.grants.drain(..extra);
            }
        } else {
            self.grants.retain(|held| {
                !(held.card == user.card && crate::identity::same(&held.resume, &user.resume))
            });
        }
        let Some(channel) = user.channel else {
            return Vec::new();
        };
        self.peers(&channel, id)
            .into_iter()
            .map(|peer| (peer, ServerMsg::PeerLeft { user_id: id }))
            .collect()
    }

    fn grant_for(&mut self, card: u64, resume: &[u8; 32]) -> bool {
        let now = Instant::now();
        self.grants.retain(|grant| grant.until > now);
        self.grants
            .iter()
            .any(|grant| grant.card == card && fits(&grant.resume, &grant.prior, resume))
    }

    fn hello(
        &mut self,
        user: Option<u32>,
        name: String,
        card: u64,
        pass: [u8; 32],
        resume: [u8; 32],
    ) -> Step {
        if user.is_some() {
            return reject(user, "already here");
        }
        if !crate::identity::same(&pass, &self.pass) {
            return reject(user, "invite was retired");
        }
        if card == 0 {
            return reject(user, "bad card");
        }
        if self.banned.contains(&card) {
            return reject(user, "not invited");
        }
        let live = self
            .users
            .iter()
            .find(|(_, existing)| {
                existing.card == card && fits(&existing.resume, &existing.prior, &resume)
            })
            .map(|(id, _)| *id);
        let granted = live.is_none() && self.grant_for(card, &resume);
        if self.locked && live.is_none() && !granted {
            return reject(user, "room is locked");
        }
        // A matching card without the resume secret stays where it is.
        if live.is_none() && self.users.values().any(|existing| existing.card == card) {
            return reject(user, "already here");
        }
        let fresh = match crate::identity::random_32() {
            Ok(fresh) => fresh,
            Err(_) => return reject(user, "unavailable"),
        };
        // The same person on a new connection keeps the seat. The others do
        // not see a leave and a join, and mute stays as it was.
        if let Some(id) = live {
            if let Some(existing) = self.users.get_mut(&id) {
                existing.name = name;
                existing.resume = fresh;
                existing.prior = Some(resume);
            }
            return Step {
                user_id: Some(id),
                replace: Some(id),
                to_self: vec![ServerMsg::Welcome {
                    user_id: id,
                    resume: fresh,
                    rooms: self.channels.clone(),
                }],
                to_others: Vec::new(),
            };
        }
        if granted {
            self.grants
                .retain(|held| !(held.card == card && fits(&held.resume, &held.prior, &resume)));
        }
        if self.users.len() >= MAX_PEOPLE {
            return reject(user, "server is full");
        }
        let id = self.next_id;
        self.next_id += 1;
        self.users.insert(
            id,
            User {
                name,
                channel: None,
                muted: false,
                deafened: false,
                card,
                resume: fresh,
                prior: Some(resume),
            },
        );
        Step {
            user_id: Some(id),
            replace: None,
            to_self: vec![ServerMsg::Welcome {
                user_id: id,
                resume: fresh,
                rooms: self.channels.clone(),
            }],
            to_others: Vec::new(),
        }
    }

    fn join(&mut self, user: Option<u32>, channel: String) -> Step {
        let Some(id) = user else {
            return reject(None, "say hello first");
        };
        let Some(existing) = self.users.get(&id) else {
            return reject(Some(id), "unknown");
        };
        if !self.channels.iter().any(|room| room == &channel) {
            return reject(Some(id), "no such channel");
        }
        if existing.channel.as_deref() == Some(channel.as_str()) {
            let members = self.members(&channel);
            let rooms = self.channels.clone();
            return Step {
                user_id: Some(id),
                replace: None,
                to_self: vec![ServerMsg::Joined {
                    channel,
                    members,
                    rooms,
                }],
                to_others: Vec::new(),
            };
        }
        let previous = existing.channel.clone();
        let name = existing.name.clone();
        let card = existing.card;
        let muted = existing.muted;
        if let Some(user) = self.users.get_mut(&id) {
            user.channel = Some(channel.clone());
        }
        let mut to_others = Vec::new();
        if let Some(previous) = previous {
            to_others.extend(
                self.peers(&previous, id)
                    .into_iter()
                    .map(|peer| (peer, ServerMsg::PeerLeft { user_id: id })),
            );
        }
        to_others.extend(self.peers(&channel, id).into_iter().map(|peer| {
            (
                peer,
                ServerMsg::PeerJoined {
                    user_id: id,
                    name: name.clone(),
                    card,
                    muted,
                },
            )
        }));
        let members = self.members(&channel);
        let rooms = self.channels.clone();
        let mut to_self = vec![ServerMsg::Joined {
            channel: channel.clone(),
            members,
            rooms,
        }];
        if let Some(log) = self.chat.get(&channel) {
            for line in log {
                to_self.push(ServerMsg::Past {
                    name: line.name.clone(),
                    text: line.text.clone(),
                    mine: line.card == card,
                });
            }
        }
        tracing::info!(user_id = id, %channel, "joined");
        Step {
            user_id: Some(id),
            replace: None,
            to_self,
            to_others,
        }
    }

    fn leave(&mut self, user: Option<u32>) -> Step {
        let Some(id) = self.known(user) else {
            return reject(user, "not in a channel");
        };
        let Some(channel) = self.users.get(&id).and_then(|u| u.channel.clone()) else {
            return reject(Some(id), "not in a channel");
        };
        if let Some(user) = self.users.get_mut(&id) {
            user.channel = None;
        }
        tracing::info!(user_id = id, "left");
        Step {
            user_id: Some(id),
            replace: None,
            to_self: vec![ServerMsg::Left],
            to_others: self
                .peers(&channel, id)
                .into_iter()
                .map(|peer| (peer, ServerMsg::PeerLeft { user_id: id }))
                .collect(),
        }
    }

    fn chat(&mut self, user: Option<u32>, text: String) -> Step {
        let Some(id) = self.known(user) else {
            return reject(user, "not in a channel");
        };
        let Some(channel) = self.users.get(&id).and_then(|u| u.channel.clone()) else {
            return reject(Some(id), "not in a channel");
        };
        let (name, card) = self
            .users
            .get(&id)
            .map(|user| (user.name.clone(), user.card))
            .unwrap_or_default();
        let log = self.chat.entry(channel.clone()).or_default();
        log.push(Said {
            card,
            name,
            text: text.clone(),
        });
        const CHAT_KEEP: usize = 200;
        if log.len() > CHAT_KEEP {
            let extra = log.len() - CHAT_KEEP;
            log.drain(..extra);
        }
        let msg = ServerMsg::Chat { user_id: id, text };
        let mut to_others = Vec::new();
        let mut to_self = Vec::new();
        for peer in self.peers(&channel, id) {
            to_others.push((peer, msg.clone()));
        }
        to_self.push(msg);
        Step {
            user_id: Some(id),
            replace: None,
            to_self,
            to_others,
        }
    }

    fn mute(&mut self, user: Option<u32>, muted: bool) -> Step {
        let Some(id) = self.known(user) else {
            return reject(user, "say hello first");
        };
        let Some(user) = self.users.get_mut(&id) else {
            return reject(Some(id), "unknown");
        };
        user.muted = muted;
        let channel = user.channel.clone();
        let msg = ServerMsg::Muted { user_id: id, muted };
        let to_others = channel
            .map(|channel| {
                self.peers(&channel, id)
                    .into_iter()
                    .map(|peer| (peer, msg.clone()))
                    .collect()
            })
            .unwrap_or_default();
        Step {
            user_id: Some(id),
            replace: None,
            to_self: vec![msg],
            to_others,
        }
    }

    fn deafen(&mut self, user: Option<u32>, deafened: bool) -> Step {
        let Some(id) = self.known(user) else {
            return reject(user, "say hello first");
        };
        if let Some(user) = self.users.get_mut(&id) {
            user.deafened = deafened;
        }
        Step {
            user_id: Some(id),
            replace: None,
            to_self: Vec::new(),
            to_others: Vec::new(),
        }
    }

    fn known(&self, user: Option<u32>) -> Option<u32> {
        user.filter(|id| self.users.contains_key(id))
    }

    fn members(&self, channel: &str) -> Vec<Member> {
        let mut members: Vec<Member> = self
            .users
            .iter()
            .filter(|(_, user)| user.channel.as_deref() == Some(channel))
            .map(|(id, user)| Member {
                user_id: *id,
                name: user.name.clone(),
                muted: user.muted,
                card: user.card,
            })
            .collect();
        members.sort_by_key(|member| member.user_id);
        members
    }

    fn peers(&self, channel: &str, except: u32) -> Vec<u32> {
        let mut peers: Vec<u32> = self
            .users
            .iter()
            .filter(|(id, user)| **id != except && user.channel.as_deref() == Some(channel))
            .map(|(id, _)| *id)
            .collect();
        peers.sort_unstable();
        peers
    }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new([0; 32])
    }
}

fn reject(user_id: Option<u32>, reason: &str) -> Step {
    tracing::info!(user_id, %reason, "rejected");
    Step {
        user_id,
        replace: None,
        to_self: vec![ServerMsg::Reject {
            reason: reason.to_string(),
        }],
        to_others: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryme_proto::{encode_voice, VoicePacket};

    fn hello(hub: &mut Hub, name: &str) -> u32 {
        let step = hub.handle(
            None,
            ClientMsg::Hello {
                name: name.into(),
                card: card_of(name),
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        step.user_id.unwrap()
    }

    fn card_of(name: &str) -> u64 {
        name.bytes().fold(1u64, |acc, byte| {
            acc.wrapping_mul(131).wrapping_add(byte as u64)
        })
    }

    fn voice(seq: u32) -> Vec<u8> {
        encode_voice(&VoicePacket {
            speaker: 0,
            seq,
            timestamp: seq * 960,
            flags: 0,
            payload: vec![seq as u8],
        })
        .unwrap()
    }

    #[test]
    fn hello_assigns_ids_and_refuses_a_second_one() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        assert_eq!(mara, 1);
        assert_eq!(jonas, 2);
        let again = hub.handle(
            Some(mara),
            ClientMsg::Hello {
                name: "Mara".into(),
                card: card_of("Mara"),
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(
            again.to_self,
            vec![ServerMsg::Reject {
                reason: "already here".into()
            }]
        );
        assert!(again.to_others.is_empty());
    }

    #[test]
    fn join_tells_the_people_already_there() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let first = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert!(first.to_others.is_empty());
        assert_eq!(
            first.to_self,
            vec![ServerMsg::Joined {
                channel: "Lobby".into(),
                members: vec![Member {
                    user_id: mara,
                    name: "Mara".into(),
                    muted: false,
                    card: card_of("Mara"),
                }],
                rooms: vec!["Lobby".into()],
            }]
        );

        let second = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert_eq!(
            second.to_others,
            vec![(
                mara,
                ServerMsg::PeerJoined {
                    user_id: jonas,
                    name: "Jonas".into(),
                    card: card_of("Jonas"),
                    muted: false,
                }
            )]
        );
        match &second.to_self[0] {
            ServerMsg::Joined { members, .. } => {
                assert_eq!(members.len(), 2);
                assert_eq!(members[0].user_id, mara);
                assert_eq!(members[1].user_id, jonas);
            }
            other => panic!("expected join, got {other:?}"),
        }
    }

    #[test]
    fn rejoining_the_same_channel_does_not_announce_again() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let again = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert!(again.to_others.is_empty());
    }

    #[test]
    fn an_unknown_channel_does_not_get_created() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let refused = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Loby".into(),
            },
        );
        assert_eq!(
            refused.to_self,
            vec![ServerMsg::Reject {
                reason: "no such channel".into(),
            }]
        );
        assert!(refused.to_others.is_empty());
        let jonas = hello(&mut hub, "Jonas");
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert_eq!(hub.voice_targets(mara, &voice(1)), vec![jonas]);
    }

    #[test]
    fn switching_channels_leaves_the_old_one() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        hub.allow("Ranked");
        let moved = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Ranked".into(),
            },
        );
        assert_eq!(
            moved.to_others,
            vec![(mara, ServerMsg::PeerLeft { user_id: jonas })]
        );
        assert!(hub.voice_targets(mara, &voice(1)) == Vec::<u32>::new());
    }

    #[test]
    fn voice_reaches_channel_mates_only() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let kit = hello(&mut hub, "Kit");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        hub.allow("Ranked");
        let _ = hub.handle(
            Some(kit),
            ClientMsg::Join {
                channel: "Ranked".into(),
            },
        );

        assert_eq!(hub.voice_targets(mara, &voice(1)), vec![jonas]);
        assert_eq!(hub.voice_targets(jonas, &voice(2)), vec![mara]);
        assert!(hub.voice_targets(kit, &voice(3)).is_empty());
        assert!(hub.voice_targets(mara, &[1, 2, 3]).is_empty());
        assert!(hub.voice_targets(99, &voice(4)).is_empty());
    }

    #[test]
    fn muted_voice_is_dropped_and_deafen_still_receives() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );

        let deaf = hub.handle(Some(jonas), ClientMsg::Deafen { deafened: true });
        assert!(deaf.to_self.is_empty());
        assert!(deaf.to_others.is_empty());
        assert!(
            hub.voice_targets(mara, &voice(1)).is_empty(),
            "a deafened listener is not sent audio"
        );

        let mute = hub.handle(Some(mara), ClientMsg::Mute { muted: true });
        assert_eq!(
            mute.to_others,
            vec![(
                jonas,
                ServerMsg::Muted {
                    user_id: mara,
                    muted: true
                }
            )]
        );
        assert!(hub.voice_targets(mara, &voice(2)).is_empty());

        let chat = hub.handle(Some(mara), ClientMsg::Chat { text: "brb".into() });
        assert_eq!(
            chat.to_others,
            vec![(
                jonas,
                ServerMsg::Chat {
                    user_id: mara,
                    text: "brb".into()
                }
            )]
        );
        assert_eq!(
            chat.to_self,
            chat.to_others
                .iter()
                .map(|(_, msg)| msg.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn chat_and_voice_before_a_channel_are_refused() {
        let mut hub = Hub::new([7; 32]);
        let before = hub.handle(
            None,
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert_eq!(
            before.to_self,
            vec![ServerMsg::Reject {
                reason: "say hello first".into()
            }]
        );
        let mara = hello(&mut hub, "Mara");
        let chat = hub.handle(Some(mara), ClientMsg::Chat { text: "hey".into() });
        assert_eq!(
            chat.to_self,
            vec![ServerMsg::Reject {
                reason: "not in a channel".into()
            }]
        );
        assert!(hub.voice_targets(mara, &voice(1)).is_empty());
    }

    #[test]
    fn leave_and_disconnect_announce_once() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );

        let left = hub.handle(Some(jonas), ClientMsg::Leave);
        assert_eq!(left.to_self, vec![ServerMsg::Left]);
        assert_eq!(
            left.to_others,
            vec![(mara, ServerMsg::PeerLeft { user_id: jonas })]
        );
        assert!(hub.voice_targets(mara, &voice(1)).is_empty());

        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let gone = hub.disconnect(jonas);
        assert_eq!(gone, vec![(mara, ServerMsg::PeerLeft { user_id: jonas })]);
        assert!(hub.disconnect(jonas).is_empty());
        assert!(hub.voice_targets(mara, &voice(2)).is_empty());
    }

    #[test]
    fn a_wrong_token_is_refused_and_admits_nobody() {
        let mut hub = Hub::new([7; 32]);
        let refused = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [8; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(refused.user_id, None);
        assert_eq!(
            refused.to_self,
            vec![ServerMsg::Reject {
                reason: "invite was retired".into()
            }]
        );
        let admitted = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(admitted.user_id, Some(1));
    }

    #[test]
    fn the_resume_secret_replaces_only_that_session() {
        let mut hub = Hub::new([7; 32]);
        let first = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        let (id, secret) = match &first.to_self[0] {
            ServerMsg::Welcome {
                user_id, resume, ..
            } => (*user_id, *resume),
            other => panic!("expected a welcome, got {other:?}"),
        };
        let _ = hub.handle(
            Some(id),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let again = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: secret,
            },
        );
        assert_eq!(again.replace, Some(id));
        assert_eq!(again.user_id, Some(id));
        assert!(again.to_others.is_empty(), "{:?}", again.to_others);
        let stolen = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [9; 32],
            },
        );
        assert_eq!(
            stolen.to_self,
            vec![ServerMsg::Reject {
                reason: "already here".into()
            }]
        );
    }

    #[test]
    fn a_fresh_hello_from_the_same_install_keeps_the_existing_member() {
        let mut hub = Hub::new([7; 32]);
        let first = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        let id = first.user_id.unwrap();
        let _ = hub.handle(
            Some(id),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        hub.confirm(id);
        let again = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(
            again.to_self,
            vec![ServerMsg::Reject {
                reason: "already here".into()
            }]
        );
        assert_eq!(again.replace, None);
        assert!(hub.cards().iter().any(|(kept, _)| *kept == id));
    }

    #[test]
    fn the_roster_stops_at_the_control_frame() {
        let mut hub = Hub::new([7; 32]);
        for index in 0..MAX_PEOPLE {
            let step = hub.handle(
                None,
                ClientMsg::Hello {
                    name: format!("p{index}"),
                    card: (index as u64) + 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
            );
            assert!(step.user_id.is_some());
        }
        let extra = hub.handle(
            None,
            ClientMsg::Hello {
                name: "extra".into(),
                card: 99,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(
            extra.to_self,
            vec![ServerMsg::Reject {
                reason: "server is full".into()
            }]
        );

        let members: Vec<ryme_proto::Member> = (0..MAX_PEOPLE as u32)
            .map(|id| ryme_proto::Member {
                user_id: id,
                name: "n".repeat(ryme_proto::MAX_NAME),
                muted: true,
                card: u64::MAX,
            })
            .collect();
        let rooms: Vec<String> = (0..MAX_ROOMS)
            .map(|index| format!("room-{index:02}"))
            .collect();
        let frame = ryme_proto::encode_server(&ServerMsg::Joined {
            channel: "c".repeat(ryme_proto::MAX_CHANNEL),
            members,
            rooms,
        })
        .unwrap();
        assert!(
            frame.len() <= ryme_proto::MAX_FRAME,
            "joined frame is {} bytes",
            frame.len()
        );
    }

    #[test]
    fn chat_returns_on_join_and_leaves_when_the_server_is_empty() {
        let mut hub = Hub::new([7; 32]);
        let mara = hello(&mut hub, "Mara");
        let jonas = hello(&mut hub, "Jonas");
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let _ = hub.handle(Some(mara), ClientMsg::Chat { text: "brb".into() });
        hub.disconnect(jonas);

        let back = hello(&mut hub, "Jonas");
        let joined = hub.handle(
            Some(back),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert!(joined.to_self.iter().any(|msg| matches!(
            msg,
            ServerMsg::Past {
                name,
                text,
                mine: false,
            } if name == "Mara" && text == "brb"
        )));

        let welcome = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: card_of("Mara"),
                pass: [7; 32],
                resume: hub.users.get(&mara).map(|user| user.resume).unwrap(),
            },
        );
        let ServerMsg::Welcome { user_id, .. } = welcome.to_self[0] else {
            panic!("welcome");
        };
        assert!(welcome.to_others.is_empty(), "{:?}", welcome.to_others);
        let rejoined = hub.handle(
            Some(user_id),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        // The seat never left the room, so the others are not told again and
        // the history is not sent a second time.
        assert!(rejoined.to_others.is_empty(), "{:?}", rejoined.to_others);
        assert!(rejoined
            .to_self
            .iter()
            .any(|msg| matches!(msg, ServerMsg::Joined { channel, .. } if channel == "Lobby")));

        hub.disconnect(back);
        hub.disconnect(user_id);
        let later = hello(&mut hub, "Ned");
        let empty = hub.handle(
            Some(later),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert!(empty
            .to_self
            .iter()
            .all(|msg| !matches!(msg, ServerMsg::Past { .. })));
    }

    #[test]
    fn a_lock_and_a_ban_refuse_new_people() {
        let mut hub = Hub::new([7; 32]);
        let first = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        let ServerMsg::Welcome { resume, .. } = &first.to_self[0] else {
            panic!("welcome");
        };
        let resume = *resume;
        hub.set_locked(true);
        let locked = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Ned".into(),
                card: 5,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(
            locked.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );
        let back = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume,
            },
        );
        assert!(back.user_id.is_some());
        hub.set_locked(false);
        hub.ban(5);
        let banned = hub.handle(
            None,
            ClientMsg::Hello {
                name: "Ned".into(),
                card: 5,
                pass: [7; 32],
                resume: [0; 32],
            },
        );
        assert_eq!(
            banned.to_self,
            vec![ServerMsg::Reject {
                reason: "not invited".into()
            }]
        );
    }

    fn sign_in(hub: &mut Hub, name: &str, card: u64, resume: [u8; 32]) -> Step {
        hub.handle(
            None,
            ClientMsg::Hello {
                name: name.into(),
                card,
                pass: [7; 32],
                resume,
            },
        )
    }

    #[test]
    fn a_dropped_member_can_reenter_a_locked_server_until_the_grant_ends() {
        let mut hub = Hub::new([7; 32]);
        let first = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let id = first.user_id.unwrap();
        let secret = match first.to_self[0] {
            ServerMsg::Welcome { resume, .. } => resume,
            _ => panic!("welcome"),
        };
        let _ = hub.handle(
            Some(id),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        hub.set_locked(true);
        hub.disconnect(id);
        let back = sign_in(&mut hub, "Mara", 4, secret);
        assert!(back.user_id.is_some());
        let back_id = back.user_id.unwrap();
        hub.disconnect(back_id);
        hub.grants.clear();
        let late = sign_in(&mut hub, "Mara", 4, secret);
        assert_eq!(
            late.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );
    }

    fn ticket(step: &Step) -> [u8; 32] {
        match step.to_self[0] {
            ServerMsg::Welcome { resume, .. } => resume,
            ref other => panic!("expected a welcome, got {other:?}"),
        }
    }

    /// The first hello carries no ticket. When that welcome is lost, the retry
    /// is the same hello again, and it must take the seat instead of "already here".
    #[test]
    fn a_lost_first_welcome_can_hello_again() {
        let mut hub = Hub::new([7; 32]);
        let first = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let again = sign_in(&mut hub, "Mara", 4, [0; 32]);
        assert_eq!(again.replace, first.user_id, "{:?}", again.to_self);
        assert!(again.user_id.is_some(), "{:?}", again.to_self);
        assert_ne!(ticket(&again), [0; 32]);

        hub.set_locked(true);
        hub.disconnect(again.user_id.unwrap());
        let back = sign_in(&mut hub, "Mara", 4, [0; 32]);
        assert!(back.user_id.is_some(), "{:?}", back.to_self);

        hub.confirm(back.user_id.unwrap());
        assert_eq!(sign_in(&mut hub, "Mara", 4, [0; 32]).user_id, None);
        hub.disconnect(back.user_id.unwrap());
        assert_eq!(
            sign_in(&mut hub, "Mara", 4, [0; 32]).to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );
        assert!(sign_in(&mut hub, "Mara", 4, ticket(&back))
            .user_id
            .is_some());
    }

    /// The seat moves when the hello is read. When the welcome is then lost, the
    /// client only has the ticket it came with.
    #[test]
    fn a_lost_welcome_does_not_lock_the_member_out() {
        let mut hub = Hub::new([7; 32]);
        let first = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let held = ticket(&first);
        let lost = sign_in(&mut hub, "Mara", 4, held);
        let again = sign_in(&mut hub, "Mara", 4, held);
        assert_eq!(again.replace, lost.user_id, "{:?}", again.to_self);
        assert_ne!(ticket(&again), held);

        // The same when the connection was noticed to be gone in between.
        hub.set_locked(true);
        hub.disconnect(again.user_id.unwrap());
        let back = sign_in(&mut hub, "Mara", 4, held);
        assert!(back.user_id.is_some(), "{:?}", back.to_self);
        hub.disconnect(back.user_id.unwrap());
        let last = sign_in(&mut hub, "Mara", 4, held);

        // An answer to the welcome ends it.
        hub.confirm(last.user_id.unwrap());
        assert_eq!(sign_in(&mut hub, "Mara", 4, held).user_id, None);
        hub.disconnect(last.user_id.unwrap());
        assert_eq!(sign_in(&mut hub, "Mara", 4, held).user_id, None);
        assert!(sign_in(&mut hub, "Mara", 4, ticket(&last))
            .user_id
            .is_some());
    }

    #[test]
    fn logout_and_kick_do_not_leave_a_reconnect_grant() {
        let mut hub = Hub::new([7; 32]);
        let first = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let id = first.user_id.unwrap();
        let secret = match first.to_self[0] {
            ServerMsg::Welcome { resume, .. } => resume,
            _ => panic!("welcome"),
        };
        hub.set_locked(true);
        let _ = hub.handle(Some(id), ClientMsg::Logout);
        let gone = sign_in(&mut hub, "Mara", 4, secret);
        assert_eq!(
            gone.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );

        hub.set_locked(false);
        let second = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let id = second.user_id.unwrap();
        let secret = match second.to_self[0] {
            ServerMsg::Welcome { resume, .. } => resume,
            _ => panic!("welcome"),
        };
        hub.set_locked(true);
        hub.forget(id);
        let kicked = sign_in(&mut hub, "Mara", 4, secret);
        assert_eq!(
            kicked.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );
    }

    #[test]
    fn a_muted_arrival_is_muted_for_the_people_already_there() {
        let mut hub = Hub::new([7; 32]);
        let mara = sign_in(&mut hub, "Mara", 4, [0; 32]).user_id.unwrap();
        let _ = hub.handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        let jonas = sign_in(&mut hub, "Jonas", 5, [0; 32]).user_id.unwrap();
        let _ = hub.handle(Some(jonas), ClientMsg::Mute { muted: true });
        let moved = hub.handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
        );
        assert!(moved
            .to_others
            .iter()
            .any(|(_, msg)| matches!(msg, ServerMsg::PeerJoined { muted: true, .. })));
    }

    #[test]
    fn reconnect_grants_stay_bounded_across_disconnects() {
        let mut hub = Hub::new([7; 32]);
        for n in 0..300 {
            let id = sign_in(&mut hub, "Mara", n as u64 + 1, [n as u8; 32])
                .user_id
                .unwrap();
            hub.disconnect(id);
        }
        assert!(hub.grants.len() <= MAX_GRANTS);
    }

    /// A restart forgets the room. The tickets written down before it still
    /// have to open a locked server, and a stranger still has to stay out.
    #[test]
    fn restored_seats_can_reenter_a_locked_server() {
        let mut hub = Hub::new([7; 32]);
        let first = sign_in(&mut hub, "Mara", 4, [0; 32]);
        let held = ticket(&first);
        hub.confirm(first.user_id.unwrap());
        let seats = hub.held_seats();
        let mut restarted = Hub::new([7; 32]);
        restarted.set_locked(true);
        for (card, resume, prior, left) in seats {
            restarted.restore_seat(card, resume, prior, left);
        }
        assert!(restarted.users.is_empty());
        let back = sign_in(&mut restarted, "Mara", 4, held);
        assert!(back.user_id.is_some(), "{:?}", back.to_self);
        let stranger = sign_in(&mut restarted, "Ned", 5, [0; 32]);
        assert_eq!(
            stranger.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );

        let mut expired = Hub::new([7; 32]);
        expired.set_locked(true);
        expired.restore_seat(4, held, None, Duration::ZERO);
        let late = sign_in(&mut expired, "Mara", 4, held);
        assert_eq!(
            late.to_self,
            vec![ServerMsg::Reject {
                reason: "room is locked".into()
            }]
        );
    }
}
