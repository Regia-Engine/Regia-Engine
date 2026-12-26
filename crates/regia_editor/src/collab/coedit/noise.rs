// SPDX-License-Identifier: MPL-2.0
//! Noise NX negotiation and ordered records for the presence session's edit socket.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use regia_net::crypto::{ClientHandshake, SecureLink, accept_handshake};
use regia_net::known_hosts::{HostTrust, KnownHosts, KnownHostsError};
use regia_net::{ServerIdentity, ServerKey};
use serde_json::json;

use super::frame::{FrameReader, MAX_BODY};
use super::{NO_EDIT_CHANNEL, Refusal};

pub(super) fn fingerprint(key: ServerKey) -> String {
    key.to_string()[..16].to_owned()
}

fn prologue() -> [u8; 32] {
    blake3::derive_key("regia_editor coedit noise nx v1", b"v1")
}

fn storage_error(error: impl std::fmt::Display) -> Refusal {
    Refusal::new("collab_io", error.to_string())
}

fn directory_lock(dir: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("identity.lock"))?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

pub(super) fn identity(project: Option<&Path>) -> io::Result<ServerIdentity> {
    match project {
        Some(project) => {
            let dir = project.join(".regia/collab");
            let _lock = directory_lock(&dir)?;
            ServerIdentity::load_or_create(&dir.join("server.key")).map_err(io::Error::other)
        }
        None => ServerIdentity::generate().map_err(io::Error::other),
    }
}

fn check_pin(project: &Path, address: SocketAddr, key: ServerKey) -> Result<(), Refusal> {
    let dir = project.join(".regia/collab");
    let _lock = directory_lock(&dir).map_err(storage_error)?;
    let file = dir.join("known_hosts.ron");
    let mut store = KnownHosts::load(&file).map_err(storage_error)?;
    match store.check(&address.to_string(), key) {
        Ok(HostTrust::Known) => Ok(()),
        Ok(HostTrust::PinnedNow) => store.save(&file).map_err(storage_error),
        Err(KnownHostsError::HostKeyChanged { pinned, offered, .. }) => Err(Refusal::with_data(
            "collab_host_key_changed",
            "The host key differs from the stored pin.",
            json!({"address": address, "pinned_fingerprint": fingerprint(pinned), "presented_fingerprint": fingerprint(offered)}),
        )),
        Err(error) => Err(storage_error(error)),
    }
}

enum Negotiation {
    Respond,
    Initiate(Box<ClientHandshake>, SocketAddr, Option<PathBuf>),
    Ready(Box<SecureLink>),
}

pub(super) struct Records {
    state: Negotiation,
    input: FrameReader,
    pub(super) key: Option<ServerKey>,
    pub(super) pinned: bool,
}

fn pack(body: &[u8], wire: &mut Vec<u8>) {
    wire.extend_from_slice(&(body.len() as u32).to_be_bytes());
    wire.extend_from_slice(body);
}

fn record_error(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "collab_bad_params",
        format!("Invalid encrypted edit record: {error}"),
    )
}

impl Records {
    pub(super) fn responder() -> Self {
        Self {
            state: Negotiation::Respond,
            input: FrameReader::default(),
            key: None,
            pinned: false,
        }
    }

    pub(super) fn initiator(
        address: SocketAddr,
        project: Option<PathBuf>,
    ) -> Result<(Self, Vec<u8>), Refusal> {
        let handshake = ClientHandshake::start(&prologue(), None).map_err(record_error)?;
        let mut first = Vec::new();
        pack(handshake.message(), &mut first);
        Ok((
            Self {
                state: Negotiation::Initiate(Box::new(handshake), address, project),
                ..Self::responder()
            },
            first,
        ))
    }

    pub(super) fn ready(&self) -> bool {
        matches!(self.state, Negotiation::Ready(_))
    }

    pub(super) fn receive(
        &mut self,
        wire: &[u8],
        identity: Option<&ServerIdentity>,
        replies: &mut Vec<u8>,
        mut accept: impl FnMut(&[u8]),
    ) -> Result<(), Refusal> {
        self.input
            .push(wire)
            .map_err(|e| Refusal::new(e.code, e.detail))?;
        while let Some(body) = self
            .input
            .next_body()
            .map_err(|e| Refusal::new(e.code, e.detail))?
        {
            match &mut self.state {
                Negotiation::Respond => {
                    let identity =
                        identity.ok_or_else(|| Refusal::new(NO_EDIT_CHANNEL, "Missing host identity."))?;
                    if body.len() != 32 {
                        return Err(record_error("invalid handshake length"));
                    }
                    let (link, reply) =
                        accept_handshake(identity, &prologue(), &body, 1).map_err(record_error)?;
                    pack(&reply, replies);
                    self.state = Negotiation::Ready(Box::new(link));
                }
                Negotiation::Initiate(..) => {
                    let Negotiation::Initiate(mut handshake, address, project) =
                        std::mem::replace(&mut self.state, Negotiation::Respond)
                    else {
                        unreachable!()
                    };
                    let key = handshake.read_reply(&body).map_err(record_error)?;
                    if let Some(project) = project {
                        check_pin(&project, address, key)?;
                        self.pinned = true;
                    }
                    self.key = Some(key);
                    self.state = Negotiation::Ready(Box::new(handshake.into_link().map_err(record_error)?));
                }
                Negotiation::Ready(link) => {
                    let plain = link.open_record(&body, MAX_BODY).map_err(record_error)?;
                    accept(&(plain.len() as u32).to_be_bytes());
                    accept(&plain);
                }
            }
        }
        Ok(())
    }

    pub(super) fn seal(&mut self, mut frames: &[u8], wire: &mut Vec<u8>) -> Result<(), Refusal> {
        let Negotiation::Ready(link) = &mut self.state else {
            return Err(Refusal::new(NO_EDIT_CHANNEL, "Handshake incomplete."));
        };
        while !frames.is_empty() {
            let prefix = frames
                .first_chunk::<4>()
                .ok_or_else(|| record_error("short length"))?;
            let len = u32::from_be_bytes(*prefix) as usize;
            let (body, rest) = frames[4..]
                .split_at_checked(len)
                .ok_or_else(|| record_error("short body"))?;
            pack(&link.seal_record(body, MAX_BODY).map_err(record_error)?, wire);
            frames = rest;
        }
        Ok(())
    }
}
