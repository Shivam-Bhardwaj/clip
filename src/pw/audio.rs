//! PipeWire mic capture. Productized from the POC3 pattern.
//!
//! Spawned on its own `std::thread`; quits when the shared shutdown flag
//! flips. Negotiates F32LE; rate and channels are picked by the graph
//! defaults (whatever wireplumber says is the user's primary mic) and
//! reported back via the channel as part of the first `AudioMsg`.

use anyhow::{Context as _, Result};
use crossbeam_channel::Sender;
use pipewire as pw;
use pw::stream::StreamFlags;
use pw::{properties::properties, spa};
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::pod::Pod;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use crate::shutdown::Shutdown;
use crate::types::AudioMsg;

/// Audio format reported by PipeWire on first negotiation.
#[derive(Debug, Copy, Clone)]
pub struct AudioFormat {
    pub rate: u32,
    pub channels: u16,
}

struct State {
    format: spa::param::audio::AudioInfoRaw,
    tx: Sender<AudioMsg>,
    format_tx: Option<Sender<AudioFormat>>,
    samples_emitted: RefCell<u64>,
    rate: RefCell<u32>,
    channels: RefCell<u16>,
    format_sent: RefCell<bool>,
    /// Monotonic time anchor for synthesizing PTS, since the buffer headers
    /// don't always carry usable timestamps on every node.
    epoch_ns: i64,
}

/// Run the PipeWire audio loop on this thread. Blocks until [`Shutdown`]
/// fires, at which point the main loop quits and this returns.
pub fn run(
    tx: Sender<AudioMsg>,
    format_tx: Sender<AudioFormat>,
    shutdown: Shutdown,
    epoch_ns: i64,
) -> Result<()> {
    pw::init();
    let main_loop = Rc::new(pw::main_loop::MainLoop::new(None)?);
    let context = pw::context::Context::new(&*main_loop)?;
    let core = context.connect(None).context("pw connect")?;

    let stream = pw::stream::Stream::new(
        &core,
        "clip-audio",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Production",
            *pw::keys::APP_NAME => "clip",
        },
    )?;

    let state = State {
        format: spa::param::audio::AudioInfoRaw::default(),
        tx,
        format_tx: Some(format_tx),
        samples_emitted: RefCell::new(0),
        rate: RefCell::new(0),
        channels: RefCell::new(0),
        format_sent: RefCell::new(false),
        epoch_ns,
    };

    let _listener = stream
        .add_local_listener_with_user_data(state)
        .param_changed(|_, st, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let (mt, mst) = match format_utils::parse_format(param) {
                Ok(v) => v,
                Err(_) => return,
            };
            if mt != MediaType::Audio || mst != MediaSubtype::Raw {
                return;
            }
            st.format.parse(param).expect("parse AudioInfoRaw");
            let rate = st.format.rate();
            let channels = st.format.channels() as u16;
            *st.rate.borrow_mut() = rate;
            *st.channels.borrow_mut() = channels;
            tracing::info!(rate, channels, "audio format negotiated");
            if !*st.format_sent.borrow() {
                if let Some(tx) = &st.format_tx {
                    let _ = tx.send(AudioFormat { rate, channels });
                }
                *st.format_sent.borrow_mut() = true;
            }
        })
        .process(|stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let size = data.chunk().size() as usize;
            if size == 0 {
                return;
            }
            let rate = *st.rate.borrow();
            let channels = *st.channels.borrow();
            if rate == 0 || channels == 0 {
                return;
            }
            let f32_count = size / std::mem::size_of::<f32>();
            let mut samples = Vec::with_capacity(f32_count);
            if let Some(bytes) = data.data() {
                let slice = &bytes[..size.min(bytes.len())];
                for chunk in slice.chunks_exact(4) {
                    samples.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                }
            }
            let samples_per_chan = (samples.len() / channels as usize) as u64;
            let emitted = *st.samples_emitted.borrow();
            let pts_ns =
                st.epoch_ns + (emitted as i128 * 1_000_000_000 / rate as i128) as i64;
            *st.samples_emitted.borrow_mut() = emitted + samples_per_chan;
            let _ = st.tx.try_send(AudioMsg {
                samples,
                pts_ns,
                rate,
                channels,
            });
        })
        .register()?;

    // Shutdown integration: poll the flag from a timer on the loop.
    let main_loop_for_timer = main_loop.clone();
    let timer = main_loop
        .loop_()
        .add_timer(move |_| {
            if shutdown.is_cancelled() {
                main_loop_for_timer.quit();
            }
        });
    // SpaResult — pipewire returns its own result type; success values are
    // not interesting and we can't propagate via `?`. The timer is internal
    // plumbing; a failure here would just delay shutdown, not corrupt state.
    let _ = timer.update_timer(
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(100)),
    );

    // Format negotiation: F32LE, defaults for rate/channels.
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&values).unwrap()];

    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    main_loop.run();
    Ok(())
}
