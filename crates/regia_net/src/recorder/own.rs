// SPDX-License-Identifier: MPL-2.0
//! A client's recording of its own stream (spec 103 § 15.1, `RecorderView::Own`, ADR-10868, ADR-11212).
//!
//! The server recorder (the parent module) is a virtual non-owner connection: it cannot hold what only one client is
//! sent. This recorder sits on the client's receive seam instead: every frame the client is delivered (owner-only values
//! of its own entities and the messages addressed to it included) goes into a `.netdemo` v2 with view kind `2`, in
//! delivery order, before the client path reads it. Its chat lines and commands come back into the file the way the
//! server returns them to it; what the client sends never enters a `.netdemo`, whose frames play by feeding a client
//! inbox.
//!
//! - The first chunk is the client's join frame: its keyframe (the frame's state) and its tick chunk (the frame
//!   itself). So a recording starts before that frame arrives, at the connect.
//! - A tick chunk's tick is the newest frame tick the client had after a delivery; a delivery that does not advance it
//!   joins the same chunk, so a frame's tick is at most its chunk's.
//! - Only the stream wire records: a state-channel frame (`ConnWire::Acked`) ends the recording with
//!   `recorder_config_invalid`. Reserved pause frames carry nothing the client applies and are not recorded.
//!
//! The file is written by the same writer thread, caps and atomic close as a server recording ([`super::sink`]).

use std::path::Path;

use regia_ecs::prelude::*;

use super::format::{self, ChunkKind, EndReason, NetDemoError, RecorderView};
use super::{
    FileRecording, FileStatus, Finished, RecorderConfig, RecorderStatus, RecordingSummary, begin_close,
    collect, keyframe_ticks, make_header, sink,
};
use crate::message::Channel;
use crate::model::{LocalPeer, NetTick};
use crate::replication::ClientReplication;
use crate::runtime::{self, Datagram, NetNode, TAG_RUMSG, TAG_TICK, TAG_UMSG};
use crate::session::PeerId;

/// A client's own-stream recorder: a resource on a client world while it records (see the module docs).
#[derive(Resource, Debug, Default)]
pub struct NetClientRecorder {
    view: Option<RecorderView>,
    file: Option<FileRecording>,
    /// A file a cap or a failure ended, waiting for `stop_recording`.
    finished: Option<Finished>,
    /// The join frame arrived: the file has its keyframe.
    joined: bool,
    /// Frames delivered before the join frame, in order: they go into the first chunk.
    early: Vec<(Channel, Vec<u8>)>,
    /// Encoded payload bytes currently retained in `early`, capped at [`format::MAX_CHUNK_BYTES`].
    early_bytes: usize,
    /// The tick chunk being built, and its tick.
    chunk: Vec<u8>,
    chunk_start: usize,
    chunk_tick: Option<NetTick>,
    /// The join frame's keyframe chunk, until it is written.
    keyframe_chunk: Vec<u8>,
    file_keyframe: Vec<u8>,
    file_chunk: Vec<u8>,
    compressor: format::ChunkCompressor,
    hz: f64,
    /// Frames recorded.
    frames: u64,
}

impl Drop for NetClientRecorder {
    fn drop(&mut self) {
        // A clean exit keeps the recording, as on a server (spec 103 § 6).
        self.flush_chunk();
        if let Some(f) = self.file.take()
            && let Err(e) = begin_close(f, EndReason::Stopped)
                .map_err(|(_, e)| e)
                .and_then(|(closing, summary)| collect(closing, summary))
        {
            tracing::warn!(target: "net", error = %e, "net.recording_lost_at_exit");
        }
    }
}

impl NetClientRecorder {
    /// A recorder writing `file`, waiting for the join frame.
    fn recording(view: RecorderView, file: FileRecording, hz: f64) -> Self {
        Self {
            view: Some(view),
            file: Some(file),
            finished: None,
            joined: false,
            early: Vec::new(),
            early_bytes: 0,
            chunk: Vec::new(),
            chunk_start: 0,
            chunk_tick: None,
            keyframe_chunk: Vec::new(),
            file_keyframe: Vec::new(),
            file_chunk: Vec::new(),
            compressor: format::ChunkCompressor::default(),
            hz,
            frames: 0,
        }
    }

    /// Whether a recording runs or waits for `stop_recording`.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.file.is_some() || self.finished.is_some()
    }

    /// Frames recorded so far.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The state for `net.replay_state`.
    #[must_use]
    pub fn status(&self) -> RecorderStatus {
        let file = match (&self.file, &self.finished) {
            (Some(f), _) => Some(FileStatus {
                path: f.path.clone(),
                bytes: f.sink.written(),
                ticks: f.ticks,
                keyframes: f.keyframes,
                first_tick: f.first_tick,
                last_tick: f.last_tick,
                ended: None,
                error: None,
            }),
            (None, Some(Finished::Closing { summary, .. })) => Some(FileStatus {
                path: summary.path.clone(),
                bytes: summary.bytes,
                ticks: summary.ticks,
                keyframes: summary.keyframes,
                first_tick: Some(summary.first_tick),
                last_tick: Some(summary.last_tick),
                ended: Some(summary.reason),
                error: None,
            }),
            (None, Some(Finished::Failed { path, error })) => Some(FileStatus {
                path: path.clone(),
                error: Some(error.to_string()),
                ..FileStatus::default()
            }),
            (None, None) => None,
        };
        RecorderStatus {
            view: self.view,
            file,
            ticks: self.file.as_ref().map_or(0, |f| f.ticks),
            ..RecorderStatus::default()
        }
    }

    /// One delivered frame, before the client path reads it.
    fn take(&mut self, channel: Channel, bytes: &[u8]) {
        if self.file.is_none() {
            return;
        }
        let Some(&tag) = bytes.first() else {
            return;
        };
        match tag {
            TAG_TICK | runtime::TAG_TICK_RUNS | TAG_UMSG | TAG_RUMSG => {}
            runtime::TAG_STATE | crate::entropy::TAG_STATE_ENTROPY => {
                self.fail(NetDemoError::ConfigInvalid(
                    "an own-stream recording needs the stream wire: this connection runs on the state channel",
                ));
                return;
            }
            // Reserved pause frames apply nothing; anything else the client path refuses.
            _ => return,
        }
        // A frame the client path cannot read was not delivered: it closes the connection instead.
        if super::playback::validate_frame(bytes).is_err() {
            return;
        }
        let Ok(tick) = format::frame_tick(bytes) else {
            return;
        };
        if !self.joined {
            if runtime::tick_removal_form(tag).is_none() {
                let added = format::FRAME_HEADER_BYTES.saturating_add(bytes.len());
                if self.early_bytes.saturating_add(added) > format::MAX_CHUNK_BYTES {
                    self.fail(NetDemoError::ConfigInvalid(
                        "frames delivered before the join frame passed the chunk limit",
                    ));
                    return;
                }
                self.early_bytes += added;
                self.early.push((channel, bytes.to_vec()));
                return;
            }
            self.join(tick, channel, bytes);
            return;
        }
        if self.chunk_tick.is_none_or(|t| tick > t) {
            self.flush_chunk();
            if self.file.is_none() {
                return;
            }
            self.chunk.clear();
            self.chunk_start = format::begin_chunk(&mut self.chunk, ChunkKind::Tick, tick);
            self.chunk_tick = Some(tick);
        }
        let payload_len = self
            .chunk
            .len()
            .saturating_sub(self.chunk_start + format::CHUNK_HEADER_BYTES);
        let added = format::FRAME_HEADER_BYTES.saturating_add(bytes.len());
        if payload_len.saturating_add(added) > format::MAX_CHUNK_BYTES {
            self.chunk.clear();
            self.chunk_tick = None;
            if self.file.as_ref().is_some_and(|f| f.first_tick.is_some()) {
                // An own stream has no later keyframe to bring the state back: the file ends before the gap.
                self.finish(EndReason::SizeCap);
            } else {
                self.fail(NetDemoError::ConfigInvalid(
                    "the first tick chunk passed the chunk limit",
                ));
            }
            return;
        }
        format::put_frame(&mut self.chunk, channel, bytes);
        self.frames += 1;
    }

    /// The join frame: the keyframe is its state, the first tick chunk holds what came before it and the frame.
    fn join(&mut self, tick: NetTick, channel: Channel, bytes: &[u8]) {
        let state = match super::playback::state_only_frame(bytes) {
            Ok(Some(state)) => state,
            _ => return,
        };
        let early = std::mem::take(&mut self.early);
        self.early_bytes = 0;
        let kept: Vec<(Channel, Vec<u8>)> = early
            .into_iter()
            // A frame newer than the join cannot sit in its chunk; the client path drops it as stale anyway.
            .filter(|(_, frame)| format::frame_tick(frame).is_ok_and(|t| t <= tick))
            .collect();
        let payload_len = kept.iter().fold(
            format::FRAME_HEADER_BYTES.saturating_add(bytes.len()),
            |acc, (_, f)| {
                acc.saturating_add(format::FRAME_HEADER_BYTES)
                    .saturating_add(f.len())
            },
        );
        if payload_len > format::MAX_CHUNK_BYTES {
            self.fail(NetDemoError::ConfigInvalid(
                "frames delivered before the join frame passed the chunk limit",
            ));
            return;
        }
        self.joined = true;
        self.keyframe_chunk.clear();
        let start = format::begin_chunk(&mut self.keyframe_chunk, ChunkKind::Keyframe, tick);
        self.keyframe_chunk.extend_from_slice(&state);
        if !format::finish_chunk(&mut self.keyframe_chunk, start) {
            self.fail(NetDemoError::Io(
                "the join frame is over the chunk limit".to_string(),
            ));
            return;
        }
        self.chunk.clear();
        self.chunk_start = format::begin_chunk(&mut self.chunk, ChunkKind::Tick, tick);
        self.chunk_tick = Some(tick);
        for (c, early) in kept {
            format::put_frame(&mut self.chunk, c, &early);
            self.frames += 1;
        }
        format::put_frame(&mut self.chunk, channel, bytes);
        self.frames += 1;
    }

    /// Writes the chunk being built (and, before the first, the header and the keyframe). Caps end the file here.
    fn flush_chunk(&mut self) {
        let Some(tick) = self.chunk_tick.take() else {
            return;
        };
        if self.file.is_none() {
            return;
        }
        let _span = tracing::trace_span!("net_recorder_own").entered();
        if !format::finish_chunk(&mut self.chunk, self.chunk_start) {
            // An own stream has no later keyframe to bring the state back: the file ends before the gap.
            self.chunk.clear();
            self.finish(EndReason::SizeCap);
            return;
        }
        format::compressed_chunk_copy(
            &self.keyframe_chunk,
            &mut self.file_keyframe,
            &mut self.compressor,
        );
        format::compressed_chunk_copy(&self.chunk, &mut self.file_chunk, &mut self.compressor);
        self.keyframe_chunk.clear();
        self.chunk.clear();
        let hz = self.hz;
        let Some(f) = self.file.as_mut() else {
            return;
        };
        if let Some(first) = f.first_tick.filter(|_| f.max_seconds > 0.0)
            && f64::from(tick.0.saturating_sub(first.0)) / hz >= f64::from(f.max_seconds)
        {
            self.finish(EndReason::TimeCap);
            return;
        }
        let header = f.header.take().map(|mut h| {
            h.first_tick = tick;
            h.encode()
        });
        if let Some(crc) = header
            .as_deref()
            .and_then(|h| h.get(16..20))
            .and_then(|b| b.try_into().ok())
        {
            f.header_crc = Some(u32::from_le_bytes(crc));
        }
        let incoming = header.as_ref().map_or(0, Vec::len) + self.file_keyframe.len() + self.file_chunk.len();
        if f.max_bytes > 0 && f.sink.written() + (incoming + format::END_CHUNK_BYTES) as u64 > f.max_bytes {
            self.finish(EndReason::SizeCap);
            return;
        }
        let mut failed = None;
        for (i, part) in [
            header.as_deref().unwrap_or(&[]),
            self.file_keyframe.as_slice(),
            self.file_chunk.as_slice(),
        ]
        .into_iter()
        .enumerate()
        {
            if part.is_empty() {
                continue;
            }
            match f.sink.write(part) {
                Ok(true) => {
                    if i == 1 {
                        f.keyframes += 1;
                    }
                }
                Ok(false) => {
                    failed = Some(Ok(()));
                    break;
                }
                Err(e) => {
                    failed = Some(Err(e));
                    break;
                }
            }
        }
        match failed {
            None => {
                f.first_tick = f.first_tick.or(Some(tick));
                f.last_tick = Some(tick);
                f.ticks += 1;
            }
            Some(Ok(())) => self.finish(EndReason::DiskSlow),
            Some(Err(e)) => self.fail(e),
        }
    }

    /// Ends the file: the writer thread syncs and renames it; nothing here waits for the disk.
    fn finish(&mut self, reason: EndReason) {
        let Some(f) = self.file.take() else {
            return;
        };
        self.finished = Some(match begin_close(f, reason) {
            Ok((closing, summary)) => Finished::Closing { closing, summary },
            Err((path, error)) => Finished::Failed { path, error },
        });
    }

    fn fail(&mut self, error: NetDemoError) {
        self.early = Vec::new();
        self.early_bytes = 0;
        self.chunk.clear();
        self.chunk_tick = None;
        self.keyframe_chunk.clear();
        if let Some(f) = self.file.take() {
            let path = f.path.clone();
            f.sink.abandon();
            tracing::warn!(target: "net", error = %error, "net.recorder_own_failed");
            self.finished = Some(Finished::Failed { path, error });
        }
    }
}

/// `start_recording` on a client world with `RecorderView::Own(peer)`.
pub(super) fn start(
    world: &mut World,
    path: &Path,
    peer: PeerId,
    config: &RecorderConfig,
) -> Result<(), NetDemoError> {
    runtime::ensure_resources(world);
    if world
        .get_resource::<NetClientRecorder>()
        .is_some_and(NetClientRecorder::is_busy)
    {
        return Err(NetDemoError::Busy("file"));
    }
    if world.get_resource::<LocalPeer>().and_then(|p| p.0) != Some(peer) {
        return Err(NetDemoError::ViewInvalid(peer.0));
    }
    if config.max_seconds < 0.0 || !config.max_seconds.is_finite() {
        return Err(NetDemoError::ConfigInvalid("max_seconds"));
    }
    if config.max_bytes > 0 && config.max_bytes < 4096 {
        return Err(NetDemoError::ConfigInvalid(
            "max_bytes must be 0 or at least 4096",
        ));
    }
    let hz = runtime::tick_hz(world);
    let every = keyframe_ticks(config.keyframe_every_s, hz)?;
    // The join frame is the file's keyframe: once it has arrived there is no full state to start from.
    let joined = world.resource::<ClientReplication>().applied.is_some()
        || world.resource::<NetNode>().pending_counts().0 > 0;
    if joined {
        return Err(NetDemoError::ConfigInvalid(
            "an own-stream recording starts before the client's join frame, which is its keyframe",
        ));
    }
    let sink = sink::FileSink::create(path, config.overwrite, &[])?;
    let view = RecorderView::Own(peer);
    let header = make_header(world, every, view, &config.level);
    let file = FileRecording::new(sink, path.to_path_buf(), config, every, header, String::new());
    world.insert_resource(NetClientRecorder::recording(view, file, hz));
    Ok(())
}

/// `stop_recording` on a client world: writes the chunk being built, closes the file and waits for the rename.
pub(super) fn stop(world: &mut World) -> Result<RecordingSummary, NetDemoError> {
    let Some(mut rec) = world.remove_resource::<NetClientRecorder>() else {
        return Err(NetDemoError::Idle);
    };
    rec.flush_chunk();
    if let Some(f) = rec.file.take() {
        return begin_close(f, EndReason::Stopped)
            .map_err(|(_, e)| e)
            .and_then(|(closing, summary)| collect(closing, summary));
    }
    match rec.finished.take() {
        Some(Finished::Closing { closing, summary }) => collect(closing, summary),
        Some(Finished::Failed { error, .. }) => Err(error),
        None => Err(NetDemoError::Idle),
    }
}

/// `NetSet::Receive` on a client: the frames delivered this tick, in order, before the client path reads them.
pub(crate) fn deliver(world: &mut World, inbox: &[Datagram]) {
    let Some(mut rec) = world.get_resource_mut::<NetClientRecorder>() else {
        return;
    };
    if rec.file.is_none() {
        return;
    }
    for d in inbox {
        rec.take(d.channel, &d.bytes);
        if rec.file.is_none() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitWriter;
    use crate::message::MAX_MESSAGE_BYTES;
    use crate::model::NetMode;
    use crate::settings::{NetSettings, StateChannel};

    fn big_rumsg_frame(tick: NetTick, messages: usize) -> Vec<u8> {
        let mut w = BitWriter::with_capacity(messages * MAX_MESSAGE_BYTES + 256);
        w.write_bits(u64::from(TAG_RUMSG), 8);
        w.write_varint(u64::from(tick.0));
        w.write_varint(messages as u64);
        let payload = vec![0x5Au8; MAX_MESSAGE_BYTES];
        for _ in 0..messages {
            w.write_varint(0);
            w.write_bool(false);
            w.write_varint(payload.len() as u64);
            w.write_bytes(&payload);
        }
        w.finish()
    }

    #[test]
    fn pre_join_buffer_releases_memory_and_refuses_further_frames_on_overflow() {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "netdemo-own-cap-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("own.netdemo");

        let mut world = World::new();
        world.insert_resource(NetMode::Client);
        let peer = PeerId(1);
        world.insert_resource(LocalPeer(Some(peer)));
        let mut settings = NetSettings::default();
        settings.replication.state_channel = StateChannel::Reliable;
        world.insert_resource(settings);
        runtime::ensure_resources(&mut world);
        start(
            &mut world,
            &path,
            peer,
            &RecorderConfig {
                view: RecorderView::Own(peer),
                ..RecorderConfig::default()
            },
        )
        .expect("starts");

        let frame = big_rumsg_frame(NetTick(0), 16);
        let per_frame = format::FRAME_HEADER_BYTES + frame.len();
        let max_fit = format::MAX_CHUNK_BYTES / per_frame;

        {
            let mut rec = world.resource_mut::<NetClientRecorder>();
            for _ in 0..max_fit {
                rec.take(Channel::ReliableUnordered, &frame);
                assert!(rec.file.is_some());
                assert!(rec.early_bytes <= format::MAX_CHUNK_BYTES);
            }
            // One more frame crosses MAX_CHUNK_BYTES and must fail immediately and free `early`.
            rec.take(Channel::ReliableUnordered, &frame);
            assert!(rec.file.is_none());
            assert!(rec.early.is_empty());
            assert_eq!(rec.early_bytes, 0);
            // Subsequent deliveries after failure must not re-grow `early`.
            rec.take(Channel::ReliableUnordered, &frame);
            assert!(rec.early.is_empty());
            assert_eq!(rec.early_bytes, 0);
        }

        let err = stop(&mut world).expect_err("failed with recorder_config_invalid");
        assert_eq!(err.code(), "recorder_config_invalid");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
