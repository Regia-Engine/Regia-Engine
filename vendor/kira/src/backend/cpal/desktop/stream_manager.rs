mod send_on_drop;

use std::{
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
		mpsc::{Receiver, Sender, channel},
	},
	thread::Thread,
	time::{Duration, Instant},
};

use super::renderer_with_cpu_usage::RendererWithCpuUsage;
use cpal::{
	BufferSize, Device, Stream, StreamConfig,
	traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use send_on_drop::SendOnDrop;

use super::super::Error;

const CHECK_STREAM_INTERVAL: Duration = Duration::from_millis(500);

/// Regia patch (ADR-16176): how long [`StreamManagerController::stop`] waits for the stream
/// thread to drop its stream and renderer. A device teardown that takes longer finishes on that
/// thread after `stop` returns.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Regia patch (ADR-16176): stream manager threads that have started and not yet ended.
static LIVE_STREAM_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Regia patch (ADR-16176): the number of output stream threads that are still running, each
/// one holding an OS audio stream and a renderer with its mixer buffers. Every [`CpalBackend`]
/// that started adds one; dropping the backend ends its thread before the drop returns (unless
/// the device teardown outlasts a bounded wait), so a caller that drops and recreates its
/// `AudioManager` can check that the count returns to its baseline.
///
/// [`CpalBackend`]: super::CpalBackend
#[must_use]
pub fn live_stream_threads() -> usize {
	LIVE_STREAM_THREADS.load(Ordering::Acquire)
}

/// Regia patch (ADR-16176): held by a stream manager thread for its whole life. Dropped last on
/// that thread, after the stream and renderer: it lowers [`LIVE_STREAM_THREADS`] and then, by
/// dropping its sender, wakes a [`StreamManagerController::stop`] waiting on the thread's end.
struct LiveStreamThread {
	_ended: Sender<()>,
}

impl LiveStreamThread {
	fn new() -> (Self, Receiver<()>) {
		let (ended, ended_receiver) = channel();
		LIVE_STREAM_THREADS.fetch_add(1, Ordering::AcqRel);
		(Self { _ended: ended }, ended_receiver)
	}
}

impl Drop for LiveStreamThread {
	fn drop(&mut self) {
		LIVE_STREAM_THREADS.fetch_sub(1, Ordering::AcqRel);
	}
}

#[allow(clippy::large_enum_variant)]
enum State {
	Empty,
	Idle {
		renderer: RendererWithCpuUsage,
	},
	Running {
		stream: Stream,
		renderer_consumer: Consumer<RendererWithCpuUsage>,
	},
}

pub(super) struct StreamManagerController {
	should_drop: Arc<AtomicBool>,
	num_stream_errors_discarded: Arc<AtomicU64>,
	handled_stream_error_consumer: Mutex<Consumer<cpal::Error>>,
	/// Regia patch (ADR-16176): the stream manager thread, unparked by `stop`.
	thread: Thread,
	/// Regia patch (ADR-16176): disconnects when the stream manager thread has ended.
	thread_ended: Mutex<Receiver<()>>,
}

impl StreamManagerController {
	/// Regia patch (ADR-16176): wakes the stream manager thread, which drops the stream and
	/// the renderer and ends, and waits up to [`STOP_WAIT`] for that. Upstream only set the
	/// flag, which the thread read after its current 500 ms sleep: every backend dropped within
	/// that window kept its OS stream and its renderer's buffers alive meanwhile, so a fast
	/// suspend/resume cycle accumulated one live stream per cycle.
	pub fn stop(&self) {
		self.should_drop.store(true, Ordering::SeqCst);
		self.thread.unpark();
		if let Ok(thread_ended) = self.thread_ended.lock() {
			// `Err(Disconnected)` is the thread's end; a timeout leaves the teardown to it.
			let _ = thread_ended.recv_timeout(STOP_WAIT);
		}
	}

	#[must_use]
	pub fn num_stream_errors_discarded(&self) -> u64 {
		self.num_stream_errors_discarded.load(Ordering::Acquire)
	}

	pub fn pop_handled_error(&mut self) -> Option<cpal::Error> {
		self.handled_stream_error_consumer
			.get_mut()
			.unwrap()
			.pop()
			.ok()
	}
}

/// Starts a cpal stream and restarts it if needed
/// in the case of device changes or disconnections.
pub(super) struct StreamManager {
	state: State,
	device_id: String,
	sample_rate: u32,
	// Regia patch (ADR-8784): only the default-device check reads this field, and kira disables that check on
	// macOS (kira issue 38), so the path dependency warned `dead_code` in every macOS build.
	#[cfg_attr(
		target_os = "macos",
		expect(dead_code, reason = "the default-device check that reads it is disabled on macOS")
	)]
	custom_device: bool,
	buffer_size: BufferSize,
	/// Regia patch (ADR-12393): called once on each stream thread, from its first data callback.
	stream_thread_init: Option<fn()>,
}

impl StreamManager {
	pub fn start(
		renderer: RendererWithCpuUsage,
		device: Device,
		mut config: StreamConfig,
		custom_device: bool,
		buffer_size: BufferSize,
		stream_thread_init: Option<fn()>,
	) -> Result<StreamManagerController, Error> {
		let should_drop = Arc::new(AtomicBool::new(false));
		let should_drop_clone = should_drop.clone();

		let num_stream_errors_discarded = Arc::new(AtomicU64::new(0));
		let num_stream_errors_discarded_clone = num_stream_errors_discarded.clone();

		let (mut handled_stream_error_producer, handled_stream_error_consumer) =
			RingBuffer::new(64);

		let (mut initial_result_producer, mut initial_result_consumer) = RingBuffer::new(1);

		let (live, thread_ended) = LiveStreamThread::new();
		let thread = std::thread::spawn(move || {
			// Regia patch (ADR-16176): the first local, so it drops after the stream manager.
			let _live = live;
			let mut stream_manager = StreamManager {
				state: State::Idle { renderer },
				device_id: device_id(&device),
				sample_rate: config.sample_rate,
				custom_device,
				buffer_size,
				stream_thread_init,
			};
			let mut unhandled_stream_error_consumer = match stream_manager.start_stream(
				&device,
				&mut config,
				num_stream_errors_discarded.clone(),
			) {
				Ok(unhandled_stream_error_consumer) => {
					initial_result_producer.push(Ok(())).unwrap();
					unhandled_stream_error_consumer
				}
				Err(err) => {
					initial_result_producer.push(Err(err)).unwrap();
					return;
				}
			};
			let mut next_check = Instant::now() + CHECK_STREAM_INTERVAL;
			loop {
				// Regia patch (ADR-16176): parked rather than asleep, so `stop` (which unparks)
				// ends the thread at once instead of after the rest of the interval.
				std::thread::park_timeout(next_check.saturating_duration_since(Instant::now()));
				if should_drop.load(Ordering::SeqCst) {
					break;
				}
				let now = Instant::now();
				if now < next_check {
					// A spurious wake-up: the check keeps its interval.
					continue;
				}
				next_check = now + CHECK_STREAM_INTERVAL;
				stream_manager.check_stream(
					&mut unhandled_stream_error_consumer,
					&mut handled_stream_error_producer,
					&num_stream_errors_discarded,
				);
			}
		});

		loop {
			if let Ok(result) = initial_result_consumer.pop() {
				result?;
				break;
			}
			std::thread::sleep(Duration::from_micros(100));
		}

		Ok(StreamManagerController {
			should_drop: should_drop_clone,
			num_stream_errors_discarded: num_stream_errors_discarded_clone,
			handled_stream_error_consumer: Mutex::new(handled_stream_error_consumer),
			thread: thread.thread().clone(),
			thread_ended: Mutex::new(thread_ended),
		})
	}

	/// Restarts the stream if the audio device gets disconnected.
	///
	/// Regia patch (ADR-8830): a restart that cannot open the device no longer panics this thread
	/// (upstream unwrapped `start_stream`, an abort under `panic = "abort"`). The renderer is kept,
	/// the manager stays idle, and the restart is retried on every check until a device opens.
	fn check_stream(
		&mut self,
		unhandled_stream_error_consumer: &mut Consumer<cpal::Error>,
		handled_stream_error_producer: &mut Producer<cpal::Error>,
		num_stream_errors_discarded: &Arc<AtomicU64>,
	) {
		// Regia patch: an earlier restart failed; try the default device again.
		if let State::Idle { .. } = &self.state {
			self.restart_on_default_device(
				unhandled_stream_error_consumer,
				num_stream_errors_discarded,
			);
			return;
		}
		if let State::Running { .. } = &self.state {
			while let Ok(error) = unhandled_stream_error_consumer.pop() {
				match error.kind() {
					// check for device disconnection
					cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated => {
						// Regia patch: stop only a running stream (a second disconnection error
						// queued behind a failed restart finds the manager idle).
						if let State::Running { .. } = &self.state {
							self.stop_stream();
						}
						self.restart_on_default_device(
							unhandled_stream_error_consumer,
							num_stream_errors_discarded,
						);
					}
					// cpal::ErrorKind::BackendSpecific { err: _ } | StreamError::BufferUnderrun => {}
					_ => {}
				}
				match handled_stream_error_producer.push(error) {
					Ok(()) => {}
					Err(PushError::Full(_stream_error)) => {
						num_stream_errors_discarded.fetch_add(1, Ordering::AcqRel);
					}
				}
			}
			// check for device changes if a custom device hasn't been specified
			// Disabled on macos due to audio artifacts that seem to occur when the device is
			// queried while playing.
			// see: https://github.com/tesselode/kira/issues/38
			#[cfg(not(target_os = "macos"))]
			if !self.custom_device && matches!(self.state, State::Running { .. }) {
				if let Ok((device, mut config)) = default_device_and_config() {
					let device_id = device_id(&device);
					let sample_rate = config.sample_rate;
					if device_id != self.device_id || sample_rate != self.sample_rate {
						self.stop_stream();
						// Regia patch: a failed start leaves the manager idle (retried above).
						if let Ok(consumer) = self.start_stream(
							&device,
							&mut config,
							num_stream_errors_discarded.clone(),
						) {
							*unhandled_stream_error_consumer = consumer;
						}
					}
				}
			}
		}
	}

	/// Regia patch (ADR-8830): starts a stream on the default device if one is available. On
	/// failure the manager stays idle with its renderer, and the next check tries again.
	fn restart_on_default_device(
		&mut self,
		unhandled_stream_error_consumer: &mut Consumer<cpal::Error>,
		num_stream_errors_discarded: &Arc<AtomicU64>,
	) {
		if !matches!(self.state, State::Idle { .. }) {
			return;
		}
		if let Ok((device, mut config)) = default_device_and_config() {
			if let Ok(consumer) =
				self.start_stream(&device, &mut config, num_stream_errors_discarded.clone())
			{
				*unhandled_stream_error_consumer = consumer;
			}
		}
	}

	fn start_stream(
		&mut self,
		device: &Device,
		config: &mut StreamConfig,
		num_stream_errors_discarded: Arc<AtomicU64>,
	) -> Result<Consumer<cpal::Error>, Error> {
		let mut renderer =
			if let State::Idle { renderer } = std::mem::replace(&mut self.state, State::Empty) {
				renderer
			} else {
				panic!("trying to start a stream when the stream manager is not idle");
			};
		config.buffer_size = self.buffer_size; // this won't change anything if the buffer size is BufferSize::Default
		let device_id = device_id(device);
		let sample_rate = config.sample_rate;
		if sample_rate != self.sample_rate {
			renderer.on_change_sample_rate(sample_rate);
		}
		self.device_id = device_id;
		self.sample_rate = sample_rate;
		let (mut renderer_wrapper, renderer_consumer) = SendOnDrop::new(renderer);
		let (mut unhandled_stream_error_producer, unhandled_stream_error_consumer) =
			RingBuffer::new(64);
		let channels = config.channels;
		// Regia patch (ADR-12393): taken on the first callback, so it runs once per stream, on
		// the stream's own thread.
		let mut stream_thread_init = self.stream_thread_init;
		let built = device.build_output_stream(
			*config,
			move |data: &mut [f32], _| {
				if let Some(init) = stream_thread_init.take() {
					init();
				}
				#[cfg(feature = "assert_no_alloc")]
				assert_no_alloc::assert_no_alloc(|| {
					process_renderer(&mut renderer_wrapper, data, channels, sample_rate);
				});
				#[cfg(not(feature = "assert_no_alloc"))]
				process_renderer(&mut renderer_wrapper, data, channels, sample_rate);
			},
			move |error| match unhandled_stream_error_producer.push(error) {
				Ok(()) => {}
				Err(PushError::Full(_stream_error)) => {
					num_stream_errors_discarded.fetch_add(1, Ordering::AcqRel);
				}
			},
			None,
		);
		// Regia patch (ADR-8830): on failure the data callback (and the stream, if one was built)
		// is dropped, which sends the renderer back; keep it so a later start can use it. Upstream
		// lost the renderer here and left the manager `Empty`.
		let stream = match built {
			Ok(stream) => stream,
			Err(error) => {
				self.take_back_renderer(renderer_consumer);
				return Err(error.into());
			}
		};
		if let Err(error) = stream.play() {
			drop(stream);
			self.take_back_renderer(renderer_consumer);
			return Err(error.into());
		}
		self.state = State::Running {
			stream,
			renderer_consumer,
		};
		Ok(unhandled_stream_error_consumer)
	}

	/// Regia patch (ADR-8830): after a failed start, puts the renderer the dropped callback sent
	/// back into `State::Idle`.
	fn take_back_renderer(&mut self, mut renderer_consumer: Consumer<RendererWithCpuUsage>) {
		if let Ok(renderer) = renderer_consumer.pop() {
			self.state = State::Idle { renderer };
		}
	}

	fn stop_stream(&mut self) {
		if let State::Running {
			mut renderer_consumer,
			stream,
			..
		} = std::mem::replace(&mut self.state, State::Empty)
		{
			drop(stream);
			let renderer = renderer_consumer
				.pop()
				.expect("Could not retrieve the renderer after dropping a stream");
			self.state = State::Idle { renderer };
		} else {
			panic!("Trying to stop the stream when it's not running")
		}
	}
}

fn default_device_and_config() -> Result<(Device, StreamConfig), Error> {
	let host = cpal::default_host();
	let device = host
		.default_output_device()
		.ok_or(Error::NoDefaultOutputDevice)?;
	let config = device.default_output_config()?.config();
	Ok((device, config))
}

fn device_id(device: &Device) -> String {
	match device.id() {
		Ok(id) => format!("{}", id),
		Err(_) => "device id unavailable".to_string(),
	}
}

fn process_renderer(
	renderer: &mut SendOnDrop<RendererWithCpuUsage>,
	data: &mut [f32],
	channels: u16,
	sample_rate: u32,
) {
	renderer.on_start_processing();
	renderer.process(data, channels, sample_rate);
}
