//! Audio playback for local collection media referenced by Card IR.

use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

static ACTIVE_SINK: OnceLock<Mutex<Option<Arc<rodio::Sink>>>> = OnceLock::new();
type StopRecording = mpsc::Sender<mpsc::SyncSender<Result<(), String>>>;
static ACTIVE_RECORDING: OnceLock<Mutex<Option<StopRecording>>> = OnceLock::new();

struct WavWriter {
    file: File,
    sample_rate: u32,
    channels: u16,
    sample_count: u32,
    error: Option<String>,
}

impl WavWriter {
    fn new(path: &Path, sample_rate: u32, channels: u16) -> Result<Self, String> {
        let mut file = File::create(path).map_err(|error| format!("创建录音文件失败：{error}"))?;
        file.write_all(&[0; 44]).map_err(|error| format!("初始化录音文件失败：{error}"))?;
        Ok(Self { file, sample_rate, channels, sample_count: 0, error: None })
    }

    fn push<T>(&mut self, samples: &[T], convert: impl Fn(&T) -> i16) {
        if self.error.is_some() { return; }
        for sample in samples {
            let bytes = convert(sample).to_le_bytes();
            if let Err(error) = self.file.write_all(&bytes) {
                self.error = Some(format!("写入录音数据失败：{error}"));
                return;
            }
            self.sample_count = self.sample_count.saturating_add(1);
        }
    }

    fn finish(mut self) -> Result<(), String> {
        if let Some(error) = self.error.take() { return Err(error); }
        let data_size = self.sample_count.saturating_mul(2);
        let byte_rate = self.sample_rate.saturating_mul(self.channels as u32).saturating_mul(2);
        let block_align = self.channels.saturating_mul(2);
        self.file.seek(SeekFrom::Start(0)).map_err(|error| format!("完成录音文件失败：{error}"))?;
        self.file.write_all(b"RIFF").and_then(|_| self.file.write_all(&(36_u32.saturating_add(data_size)).to_le_bytes()))
            .and_then(|_| self.file.write_all(b"WAVEfmt ")).and_then(|_| self.file.write_all(&16_u32.to_le_bytes()))
            .and_then(|_| self.file.write_all(&1_u16.to_le_bytes())).and_then(|_| self.file.write_all(&self.channels.to_le_bytes()))
            .and_then(|_| self.file.write_all(&self.sample_rate.to_le_bytes())).and_then(|_| self.file.write_all(&byte_rate.to_le_bytes()))
            .and_then(|_| self.file.write_all(&block_align.to_le_bytes())).and_then(|_| self.file.write_all(&16_u16.to_le_bytes()))
            .and_then(|_| self.file.write_all(b"data")).and_then(|_| self.file.write_all(&data_size.to_le_bytes()))
            .and_then(|_| self.file.flush())
            .map_err(|error| format!("完成录音文件失败：{error}"))
    }
}

fn active_recording() -> &'static Mutex<Option<StopRecording>> {
    ACTIVE_RECORDING.get_or_init(|| Mutex::new(None))
}

/// Start capturing the default microphone as a 16-bit PCM WAV file.
pub fn start_recording(path: &Path) -> Result<(), String> {
    let mut active = active_recording().lock().map_err(|_| "录音状态不可用".to_string())?;
    if active.is_some() { return Err("已有录音正在进行。".into()); }
    let path = path.to_path_buf();
    let (stop_tx, stop_rx) = mpsc::channel::<mpsc::SyncSender<Result<(), String>>>();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    thread::Builder::new().name("anki-gpui-microphone".into()).spawn(move || {
        let result = run_recording(&path, stop_rx, ready_tx);
        let _ = result;
    }).map_err(|error| format!("启动录音线程失败：{error}"))?;
    ready_rx.recv().map_err(|error| format!("录音线程启动失败：{error}"))??;
    *active = Some(stop_tx);
    Ok(())
}

fn run_recording(path: &Path, stop_rx: mpsc::Receiver<mpsc::SyncSender<Result<(), String>>>, ready_tx: mpsc::SyncSender<Result<(), String>>) -> Result<(), String> {
    let device = cpal::default_host().default_input_device().ok_or_else(|| "找不到可用的麦克风。".to_string())?;
    let supported = device.default_input_config().map_err(|error| format!("读取麦克风格式失败：{error}"))?;
    let writer = Arc::new(Mutex::new(WavWriter::new(path, supported.sample_rate().0, supported.channels())?));
    let error_writer = writer.clone();
    let error_callback = move |error| {
        if let Ok(mut writer) = error_writer.lock() { writer.error = Some(format!("麦克风录音失败：{error}")); }
    };
    let config = supported.config();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_input_stream::<f32>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::I16 => build_input_stream::<i16>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::U16 => build_input_stream::<u16>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::I8 => build_input_stream::<i8>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::U8 => build_input_stream::<u8>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::I32 => build_input_stream::<i32>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::U32 => build_input_stream::<u32>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::I64 => build_input_stream::<i64>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::U64 => build_input_stream::<u64>(&device, &config, writer.clone(), error_callback),
        cpal::SampleFormat::F64 => build_input_stream::<f64>(&device, &config, writer.clone(), error_callback),
        format => return Err(format!("不支持麦克风采样格式：{format:?}")),
    }.map_err(|error| format!("启动麦克风失败：{error}"))?;
    stream.play().map_err(|error| format!("启动麦克风失败：{error}"))?;
    let _ = ready_tx.send(Ok(()));
    let response = stop_rx.recv().map_err(|error| format!("停止录音失败：{error}"))?;
    drop(stream);
    let writer = Arc::try_unwrap(writer).map_err(|_| "录音数据仍在写入，请稍后重试。".to_string())?
        .into_inner().map_err(|_| "录音文件不可用。".to_string())?;
    let result = writer.finish();
    let _ = response.send(result.clone());
    result
}

fn build_input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    writer: Arc<Mutex<WavWriter>>,
    error: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + Send + 'static,
    T: SampleToI16,
{
    device.build_input_stream(config, move |samples: &[T], _| {
        if let Ok(mut writer) = writer.lock() {
            writer.push(samples, |sample| sample.to_i16());
        }
    }, error, None)
}

/// Stop microphone capture and finalize the WAV header.
pub fn stop_recording() -> Result<(), String> {
    let mut active = active_recording().lock().map_err(|_| "录音状态不可用".to_string())?;
    let stop = active.as_ref().ok_or_else(|| "当前没有正在进行的录音。".to_string())?;
    let (response_tx, response_rx) = mpsc::sync_channel(1);
    stop.send(response_tx).map_err(|error| format!("停止录音失败：{error}"))?;
    let result = response_rx.recv().map_err(|error| format!("读取录音结果失败：{error}"))?;
    active.take();
    result
}

pub fn recording_active() -> bool {
    active_recording().lock().is_ok_and(|recording| recording.is_some())
}

trait SampleToI16 { fn to_i16(&self) -> i16; }
impl SampleToI16 for f32 { fn to_i16(&self) -> i16 { (self.clamp(-1.0, 1.0) * i16::MAX as f32) as i16 } }
impl SampleToI16 for f64 { fn to_i16(&self) -> i16 { (self.clamp(-1.0, 1.0) * i16::MAX as f64) as i16 } }
impl SampleToI16 for i16 { fn to_i16(&self) -> i16 { *self } }
impl SampleToI16 for u16 { fn to_i16(&self) -> i16 { (*self as i32 - 32768) as i16 } }
impl SampleToI16 for i8 { fn to_i16(&self) -> i16 { (*self as i16) << 8 } }
impl SampleToI16 for u8 { fn to_i16(&self) -> i16 { ((*self as i16) - 128) << 8 } }
impl SampleToI16 for i32 { fn to_i16(&self) -> i16 { (self >> 16) as i16 } }
impl SampleToI16 for u32 { fn to_i16(&self) -> i16 { ((*self as i64 - 2_147_483_648_i64) >> 16) as i16 } }
impl SampleToI16 for i64 { fn to_i16(&self) -> i16 { (self >> 48) as i16 } }
impl SampleToI16 for u64 { fn to_i16(&self) -> i16 { ((*self as i128 - 9_223_372_036_854_775_808_i128) >> 48) as i16 } }

fn active_sink() -> &'static Mutex<Option<Arc<rodio::Sink>>> {
    ACTIVE_SINK.get_or_init(|| Mutex::new(None))
}

/// Stop local audio currently playing in the collection.
pub fn stop() {
    if let Ok(mut active) = active_sink().lock() {
        if let Some(sink) = active.take() { sink.stop(); }
    }
}

/// Whether collection audio is currently playing through the shared sink.
pub fn is_playing() -> bool {
    active_sink().lock().ok()
        .and_then(|active| active.as_ref().map(|sink| !sink.empty() && !sink.is_paused()))
        .unwrap_or(false)
}

/// Toggle pause on the currently playing collection audio, if any.
pub fn toggle_pause() {
    if let Ok(active) = active_sink().lock() {
        if let Some(sink) = active.as_ref() {
            if sink.is_paused() { sink.play(); } else { sink.pause(); }
        }
    }
}

/// Seek within the active audio sink by a relative number of seconds.
pub fn seek_relative(seconds: i64) {
    if let Ok(active) = active_sink().lock() {
        if let Some(sink) = active.as_ref() {
            let position = sink.get_pos();
            let target = if seconds < 0 {
                position.saturating_sub(std::time::Duration::from_secs(seconds.unsigned_abs()))
            } else {
                position.saturating_add(std::time::Duration::from_secs(seconds as u64))
            };
            let _ = sink.try_seek(target);
        }
    }
}

/// Play a sequence of media files without blocking the GPUI event loop.
pub fn play(paths: Vec<PathBuf>) -> Result<(), String> {
    let existing: Vec<_> = paths.into_iter().filter(|path| path.is_file()).collect();
    if existing.is_empty() {
        return Err("卡片没有可播放的本地音频".into());
    }
    thread::Builder::new()
        .name("anki-gpui-audio".into())
        .spawn(move || { let _ = play_blocking(existing); })
        .map_err(|error| format!("启动音频播放失败：{error}"))?;
    Ok(())
}

/// Play all available files and return only after the sequence has finished.
pub fn play_blocking(paths: Vec<PathBuf>) -> Result<(), String> {
    let existing: Vec<_> = paths.into_iter().filter(|path| path.is_file()).collect();
    if existing.is_empty() { return Ok(()); }
    let (_stream, handle) = rodio::OutputStream::try_default()
        .map_err(|error| format!("打开音频设备失败：{error}"))?;
    let sink = Arc::new(rodio::Sink::try_new(&handle)
        .map_err(|error| format!("启动音频播放失败：{error}"))?);
    for path in existing {
        let file = File::open(&path).map_err(|error| format!("读取音频 {} 失败：{error}", path.display()))?;
        let source = rodio::Decoder::new(BufReader::new(file))
            .map_err(|error| format!("解码音频 {} 失败：{error}", path.display()))?;
        sink.append(source);
    }
    if let Ok(mut active) = active_sink().lock() {
        if let Some(previous) = active.replace(sink.clone()) { previous.stop(); }
    }
    sink.sleep_until_end();
    if let Ok(mut active) = active_sink().lock() {
        if active.as_ref().is_some_and(|current| Arc::ptr_eq(current, &sink)) { *active = None; }
    }
    Ok(())
}

pub fn resolve(src: &str, media: &Path) -> Option<PathBuf> {
    let raw = src.split(['?', '#']).next()?.trim();
    if raw.is_empty()
        || raw.starts_with("data:")
        || raw.starts_with("http")
        || raw.starts_with("//")
    {
        return None;
    }
    let name = percent_decode(raw).rsplit(['/', '\\']).next()?.to_owned();
    let path = media.join(name);
    path.is_file().then_some(path)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            ) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
