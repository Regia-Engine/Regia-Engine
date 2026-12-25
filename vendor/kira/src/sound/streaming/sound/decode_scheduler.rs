use std::{
	sync::{Arc, atomic::Ordering},
	time::Duration,
};

use crate::{
	frame::Frame,
	sound::{
		PlaybackState,
		streaming::{DecodeSchedulerCommandReaders, StreamingSoundSettings, decoder::Decoder},
		transport::Transport,
	},
};
use rtrb::{Consumer, Producer, RingBuffer};

use super::{Shared, TimestampedFrame};

/// Seconds of audio the streaming ring buffer holds, and how much is prefilled
/// before the sound starts playing. Sized so a stream that starts right before
/// or during a load hitch does not run dry: a stage change can stall the decode
/// thread for up to ~700 ms while the machine is saturated, and the mixer drains
/// the buffer at real time the whole while, so 1.5 s rides out a 700 ms hitch
/// with margin for the decoder to refill once it runs again.
const STREAM_BUFFER_SECS: f64 = 1.5;

/// Upper bound on the buffer in frames (2 s at 48 kHz): a decoder reporting an
/// extreme sample rate must not allocate an unbounded ring.
const STREAM_BUFFER_MAX_FRAMES: usize = 96_000;

const DECODER_THREAD_SLEEP_DURATION: Duration = Duration::from_millis(1);

pub(crate) enum NextStep {
	Continue,
	Wait,
	End,
}

pub(crate) struct DecodeScheduler<Error: Send + 'static> {
	decoder: Box<dyn Decoder<Error = Error>>,
	sample_rate: u32,
	slice: Option<(usize, usize)>,
	num_frames: usize,
	transport: Transport,
	decoder_current_frame_index: usize,
	decoded_chunk: Option<DecodedChunk>,
	command_readers: DecodeSchedulerCommandReaders,
	frame_producer: Producer<TimestampedFrame>,
	error_producer: Producer<Error>,
	shared: Arc<Shared>,
}

impl<Error: Send + 'static> DecodeScheduler<Error> {
	pub(crate) fn new(
		mut decoder: Box<dyn Decoder<Error = Error>>,
		slice: Option<(usize, usize)>,
		settings: StreamingSoundSettings,
		shared: Arc<Shared>,
		command_readers: DecodeSchedulerCommandReaders,
		error_producer: Producer<Error>,
	) -> Result<(Self, Consumer<TimestampedFrame>), Error> {
		let sample_rate = decoder.sample_rate();
		let buffer_size = ((sample_rate as f64 * STREAM_BUFFER_SECS).round() as usize)
			.clamp(1, STREAM_BUFFER_MAX_FRAMES);
		let (mut frame_producer, frame_consumer) = RingBuffer::new(buffer_size);
		// pre-seed the frame ringbuffer with a zero frame. this is the "previous" frame
		// when the sound just started.
		frame_producer
			.push(TimestampedFrame {
				frame: Frame::ZERO,
				index: 0,
			})
			.expect("The frame producer shouldn't be full because we just created it");
		let num_frames = if let Some((start, end)) = slice {
			end - start
		} else {
			decoder.num_frames()
		};
		let start_position = settings.start_position.into_samples(sample_rate);
		let decoder_current_frame_index = decoder.seek(start_position)?;
		let scheduler = Self {
			decoder,
			sample_rate,
			slice,
			num_frames,
			transport: Transport::new(
				start_position,
				settings.loop_region,
				false,
				sample_rate,
				num_frames,
			),
			decoder_current_frame_index,
			decoded_chunk: None,
			command_readers,
			frame_producer,
			error_producer,
			shared,
		};
		Ok((scheduler, frame_consumer))
	}

	#[must_use]
	pub fn current_frame(&self) -> usize {
		self.transport.position
	}

	pub fn start(mut self) {
		// Prefill the ring buffer synchronously before the worker thread takes over, so a
		// stream that starts right before or during a long frame (a load hitch saturates the
		// machine and starves the decode thread) already holds buffered audio and does not
		// underrun. `run` returns `Wait` once the buffer is full and `End` at the stream's
		// end, so this decodes at most the buffer's worth of frames.
		loop {
			match self.run() {
				Ok(NextStep::Continue) => {}
				Ok(NextStep::Wait) | Ok(NextStep::End) => break,
				Err(error) => {
					self.error_producer.push(error).ok();
					self.shared.encountered_error.store(true, Ordering::SeqCst);
					break;
				}
			}
		}
		std::thread::spawn(move || {
			loop {
				match self.run() {
					Ok(result) => match result {
						NextStep::Continue => {}
						NextStep::Wait => std::thread::sleep(DECODER_THREAD_SLEEP_DURATION),
						NextStep::End => break,
					},
					Err(error) => {
						self.error_producer.push(error).ok();
						self.shared.encountered_error.store(true, Ordering::SeqCst);
					}
				}
			}
		});
	}

	pub fn run(&mut self) -> Result<NextStep, Error> {
		// if the sound was manually stopped, end the thread
		if self.shared.state() == PlaybackState::Stopped {
			return Ok(NextStep::End);
		}
		// if the frame ringbuffer is full, sleep for a bit
		if self.frame_producer.is_full() {
			return Ok(NextStep::Wait);
		}
		// check for commands
		if let Some(loop_region) = self.command_readers.set_loop_region.read() {
			self.transport
				.set_loop_region(loop_region, self.sample_rate, self.num_frames);
		}
		if let Some(amount) = self.command_readers.seek_by.read() {
			self.seek_by(amount)?;
		}
		if let Some(position) = self.command_readers.seek_to.read() {
			self.seek_to(position)?;
		}
		let frame = self.frame_at_index(self.transport.position)?;
		self.frame_producer
			.push(TimestampedFrame {
				frame,
				index: self.transport.position,
			})
			.expect("could not push frame to frame producer");
		self.transport.increment_position(self.num_frames);
		if !self.transport.playing {
			self.shared.reached_end.store(true, Ordering::SeqCst);
			return Ok(NextStep::End);
		}
		Ok(NextStep::Continue)
	}

	fn frame_at_index(&mut self, index: usize) -> Result<Frame, Error> {
		let start = self.slice.map(|(start, _)| start).unwrap_or(0);
		let end = self.slice.map(|(_, end)| end).unwrap_or(self.num_frames);
		if index >= end - start {
			return Ok(Frame::ZERO);
		}
		let index = start + index;
		// if the requested frame is already loaded, return it
		if let Some(chunk) = &self.decoded_chunk {
			if let Some(frame) = chunk.frame_at_index(index) {
				return Ok(frame);
			}
		}
		/*
			otherwise, seek to the requested index and decode chunks sequentially
			until we get the frame we want. just because we seek to an index does
			not mean the next decoded chunk will have the frame we want (or any frame
			at all, for that matter), so we may need to decode multiple chunks to
			get the frame we care about.
		*/
		if index < self.decoder_current_frame_index {
			self.decoder_current_frame_index = self.decoder.seek(index)?;
		}
		loop {
			let decoded_chunk = DecodedChunk {
				start_index: self.decoder_current_frame_index,
				frames: self.decoder.decode()?,
			};
			self.decoder_current_frame_index += decoded_chunk.frames.len();
			self.decoded_chunk = Some(decoded_chunk);
			if let Some(chunk) = &self.decoded_chunk {
				if let Some(frame) = chunk.frame_at_index(index) {
					return Ok(frame);
				}
			}
		}
	}

	fn seek_to(&mut self, position: f64) -> Result<(), Error> {
		let index = (position * self.sample_rate as f64).round() as usize;
		self.seek_to_index(index)?;
		Ok(())
	}

	fn seek_by(&mut self, amount: f64) -> Result<(), Error> {
		let position = self.shared.position() + amount;
		self.seek_to(position)?;
		Ok(())
	}

	fn seek_to_index(&mut self, index: usize) -> Result<(), Error> {
		self.transport.seek_to(index, self.num_frames);
		self.decoder_current_frame_index = self.decoder.seek(index)?;
		Ok(())
	}
}

struct DecodedChunk {
	pub start_index: usize,
	pub frames: Vec<Frame>,
}

impl DecodedChunk {
	fn frame_at_index(&self, index: usize) -> Option<Frame> {
		if index < self.start_index {
			return None;
		}
		self.frames.get(index - self.start_index).copied()
	}
}
