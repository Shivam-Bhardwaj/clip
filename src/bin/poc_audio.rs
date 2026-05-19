// POC3: PipeWire default-mic capture → /tmp/poc_audio.raw
//
// Records 5 seconds of F32LE interleaved audio at whatever rate/channels
// the default source negotiates (typically 48000 / 2). Verify with:
//     ffplay -f f32le -ar <rate> -ac <channels> /tmp/poc_audio.raw
// or just check that the file size matches 5 * rate * channels * 4 bytes.

use anyhow::Result;
use pipewire as pw;
use pw::stream::StreamFlags;
use pw::{properties::properties, spa};
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::pod::Pod;
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

const OUT_PATH: &str = "/tmp/poc_audio.raw";
const RECORD_DURATION: Duration = Duration::from_secs(5);

struct UserData {
    file: RefCell<File>,
    format: spa::param::audio::AudioInfoRaw,
    start: RefCell<Option<Instant>>,
    bytes_written: RefCell<u64>,
    main_loop: Rc<pw::main_loop::MainLoop>,
}

fn main() -> Result<()> {
    pw::init();

    let main_loop = Rc::new(pw::main_loop::MainLoop::new(None)?);
    let context = pw::context::Context::new(&*main_loop)?;
    let core = context.connect(None)?;

    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Production",
        *pw::keys::APP_NAME => "clip-poc-audio",
    };

    let stream = pw::stream::Stream::new(&core, "poc-audio", props)?;

    let user_data = UserData {
        file: RefCell::new(File::create(OUT_PATH)?),
        format: spa::param::audio::AudioInfoRaw::default(),
        start: RefCell::new(None),
        bytes_written: RefCell::new(0),
        main_loop: main_loop.clone(),
    };

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .param_changed(|_, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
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
            user_data
                .format
                .parse(param)
                .expect("parse AudioInfoRaw");
            eprintln!(
                "negotiated: rate={} channels={} format=F32LE",
                user_data.format.rate(),
                user_data.format.channels()
            );
        })
        .process(|stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk_size = data.chunk().size() as usize;
            if let Some(samples) = data.data() {
                let bytes = &samples[..chunk_size.min(samples.len())];
                user_data
                    .file
                    .borrow_mut()
                    .write_all(bytes)
                    .expect("write samples");
                *user_data.bytes_written.borrow_mut() += bytes.len() as u64;
            }
            let now = Instant::now();
            let mut start_borrow = user_data.start.borrow_mut();
            let start = *start_borrow.get_or_insert(now);
            if now.duration_since(start) >= RECORD_DURATION {
                eprintln!(
                    "captured {} bytes in {:.2}s — quitting",
                    user_data.bytes_written.borrow(),
                    now.duration_since(start).as_secs_f64()
                );
                user_data.main_loop.quit();
            }
        })
        .register()?;

    // Request F32LE; let PipeWire pick the rate and channels from the
    // graph's defaults. We'll read them back via param_changed.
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

    let size = std::fs::metadata(OUT_PATH)?.len();
    println!("wrote {OUT_PATH} ({size} bytes)");
    Ok(())
}
