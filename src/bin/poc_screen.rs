// POC1: ashpd Screencast portal → PipeWire → /tmp/poc_screen.raw
//
// Captures ~5 seconds of monitor frames in BGRx (or whichever format the
// portal/PipeWire negotiates) to a raw file, then exits.
//
// First run will pop a GNOME portal dialog asking which monitor to share —
// pick one. Subsequent runs may also prompt because we set PersistMode::DoNot.
//
// Verify with:
//   ffplay -f rawvideo -pix_fmt <fmt> -s WxH /tmp/poc_screen.raw
// where the fmt/size are printed at runtime.

use anyhow::Result;
use ashpd::desktop::{
    PersistMode,
    screencast::{
        CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream as ScreencastStream,
    },
};
use pipewire as pw;
use pw::{properties::properties, spa, stream::StreamFlags};
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

const OUT_PATH: &str = "/tmp/poc_screen.raw";
const RECORD_DURATION: Duration = Duration::from_secs(5);

struct UserData {
    format: spa::param::video::VideoInfoRaw,
    file: RefCell<File>,
    bytes_written: RefCell<u64>,
    frames: RefCell<u64>,
    start: RefCell<Option<Instant>>,
    main_loop: Rc<pw::main_loop::MainLoop>,
}

async fn open_portal() -> ashpd::Result<(ScreencastStream, OwnedFd)> {
    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::Embedded)
                .set_sources(enumflags2::BitFlags::from(SourceType::Monitor))
                .set_multiple(false)
                .set_restore_token(None)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await?;

    let response = proxy
        .start(&session, None, Default::default())
        .await?
        .response()?;
    let stream = response
        .streams()
        .first()
        .expect("portal returned no streams")
        .to_owned();
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok((stream, fd))
}

fn capture_pipewire(node_id: u32, fd: OwnedFd) -> Result<()> {
    pw::init();
    let main_loop = Rc::new(pw::main_loop::MainLoop::new(None)?);
    let context = pw::context::Context::new(&*main_loop)?;
    let core = context.connect_fd(fd, None)?;

    let stream = pw::stream::Stream::new(
        &core,
        "poc-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let user_data = UserData {
        format: spa::param::video::VideoInfoRaw::default(),
        file: RefCell::new(File::create(OUT_PATH)?),
        bytes_written: RefCell::new(0),
        frames: RefCell::new(0),
        start: RefCell::new(None),
        main_loop: main_loop.clone(),
    };

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(|_, _, old, new| {
            eprintln!("state: {:?} → {:?}", old, new);
        })
        .param_changed(|_, ud, id, param| {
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
            ud.format.parse(param).expect("parse VideoInfoRaw");
            eprintln!(
                "negotiated: {:?} {}x{} @ {}/{} fps",
                ud.format.format(),
                ud.format.size().width,
                ud.format.size().height,
                ud.format.framerate().num,
                ud.format.framerate().denom,
            );
        })
        .process(|stream, ud| {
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
            if let Some(bytes) = data.data() {
                let slice = &bytes[..size.min(bytes.len())];
                ud.file.borrow_mut().write_all(slice).expect("write frame");
                *ud.bytes_written.borrow_mut() += slice.len() as u64;
                *ud.frames.borrow_mut() += 1;
            }
            let now = Instant::now();
            let mut start_borrow = ud.start.borrow_mut();
            let start = *start_borrow.get_or_insert(now);
            if now.duration_since(start) >= RECORD_DURATION {
                eprintln!(
                    "captured {} frames ({} bytes) in {:.2}s",
                    ud.frames.borrow(),
                    ud.bytes_written.borrow(),
                    now.duration_since(start).as_secs_f64()
                );
                ud.main_loop.quit();
            }
        })
        .register()?;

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
            // First choice = preferred. Mutter typically emits BGRx; BGRA next
            // (we'll treat the alpha plane as opaque).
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

#[tokio::main]
async fn main() -> Result<()> {
    let (stream, fd) = open_portal()
        .await
        .map_err(|e| anyhow::anyhow!("portal: {e}"))?;
    let node_id = stream.pipe_wire_node_id();
    eprintln!("portal opened: node_id={}", node_id);
    capture_pipewire(node_id, fd)?;
    let size = std::fs::metadata(OUT_PATH)?.len();
    println!("wrote {OUT_PATH} ({size} bytes)");
    Ok(())
}
