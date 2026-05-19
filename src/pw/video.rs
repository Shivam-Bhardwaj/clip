//! PipeWire screencast video capture (consumer of the portal-provided fd +
//! node id). Productized from POC1.
//!
//! Negotiates BGRx as preferred; falls back to BGRA. The encoder thread
//! treats both as 32-bit BGRx with the alpha byte discarded by swscale.

use anyhow::{Context as _, Result};
use crossbeam_channel::Sender;
use pipewire as pw;
use pw::stream::StreamFlags;
use pw::{properties::properties, spa};
use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::time::Duration;

use crate::shutdown::Shutdown;
use crate::types::FrameMsg;

/// Format negotiated by PipeWire. Sent once, on the first param_changed.
#[derive(Debug, Copy, Clone)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_denom: u32,
}

struct State {
    format: spa::param::video::VideoInfoRaw,
    tx: Sender<FrameMsg>,
    format_tx: Option<Sender<VideoFormat>>,
    epoch_ns: i64,
    first_pts_ns: RefCell<Option<i64>>,
    frames_received: RefCell<u64>,
    format_sent: RefCell<bool>,
}

/// Run the PipeWire video loop on this thread. Connects to `node_id` over
/// `fd` (from the screencast portal), captures frames, and ships them
/// through `tx`. Quits when [`Shutdown`] fires.
pub fn run(
    fd: OwnedFd,
    node_id: u32,
    tx: Sender<FrameMsg>,
    format_tx: Sender<VideoFormat>,
    shutdown: Shutdown,
    epoch_ns: i64,
) -> Result<()> {
    pw::init();
    let main_loop = Rc::new(pw::main_loop::MainLoop::new(None)?);
    let context = pw::context::Context::new(&*main_loop)?;
    let core = context.connect_fd(fd, None).context("pw connect_fd")?;

    let stream = pw::stream::Stream::new(
        &core,
        "clip-video",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::APP_NAME => "clip",
        },
    )?;

    let state = State {
        format: spa::param::video::VideoInfoRaw::default(),
        tx,
        format_tx: Some(format_tx),
        epoch_ns,
        first_pts_ns: RefCell::new(None),
        frames_received: RefCell::new(0),
        format_sent: RefCell::new(false),
    };

    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, _, old, new| {
            tracing::info!(?old, ?new, "pw video state");
        })
        .param_changed(|_, st, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let (mt, mst) = match pw::spa::param::format_utils::parse_format(param) {
                Ok(v) => v,
                Err(_) => return,
            };
            if mt != pw::spa::param::format::MediaType::Video
                || mst != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            st.format.parse(param).expect("parse VideoInfoRaw");
            tracing::info!(
                format = ?st.format.format(),
                width = st.format.size().width,
                height = st.format.size().height,
                fps_num = st.format.framerate().num,
                fps_denom = st.format.framerate().denom,
                "video format negotiated"
            );
            if !*st.format_sent.borrow() {
                if let Some(tx) = &st.format_tx {
                    let vf = VideoFormat {
                        width: st.format.size().width,
                        height: st.format.size().height,
                        fps_num: st.format.framerate().num as u32,
                        fps_denom: st.format.framerate().denom.max(1) as u32,
                    };
                    let _ = tx.send(vf);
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
            let chunk = data.chunk();
            let size = chunk.size() as usize;
            let stride = chunk.stride() as usize;
            let Some(bytes) = data.data() else { return };
            // One copy out of the pipewire-mmap into an owned Vec. Cost at
            // 4K is ~32 MB/s, well under the swscale budget on this box.
            let owned: Vec<u8> = bytes[..size.min(bytes.len())].to_vec();
            let _ = st.tx.try_send(FrameMsg {
                bytes: owned,
                stride,
                width: st.format.size().width,
                height: st.format.size().height,
                pts_ns: synth_pts(st),
            });
        })
        .register()?;

    let main_loop_for_timer = main_loop.clone();
    let timer = main_loop.loop_().add_timer(move |_| {
        if shutdown.is_cancelled() {
            main_loop_for_timer.quit();
        }
    });
    let _ = timer.update_timer(
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(100)),
    );

    // Format negotiation: BGRx first (Mutter's native), BGRA fallback.
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::RGBx,
            pw::spa::param::video::VideoFormat::RGBA,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            pw::spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            pw::spa::utils::Rectangle {
                width: 7680,
                height: 4320
            }
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 60, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction {
                num: 240,
                denom: 1
            }
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&values).unwrap()];

    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    main_loop.run();
    Ok(())
}

fn synth_pts(st: &State) -> i64 {
    let now_ns = monotonic_ns();
    let mut first = st.first_pts_ns.borrow_mut();
    if first.is_none() {
        *first = Some(now_ns);
    }
    *st.frames_received.borrow_mut() += 1;
    now_ns - st.epoch_ns
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime with CLOCK_MONOTONIC is safe; the timespec
    // pointer is valid for the duration of the call.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as i64) * 1_000_000_000 + ts.tv_nsec as i64
}
