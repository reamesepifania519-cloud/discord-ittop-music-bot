use crate::{Server, voice_channel};
use anyhow::{Context as _, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use serenity::{
    all::{Context, UserId},
    async_trait,
};
use songbird::{
    Call, Config, CoreEvent, Event, EventContext, EventHandler,
    driver::{
        DecodeMode,
        opus::{Channels as OpusChannels, Decoder as OpusDecoder},
    },
    packet::Packet,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Semaphore, mpsc},
    time::{timeout, timeout_at},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const SAMPLE_RATE: u32 = 16_000;
const SECOND_BYTES: usize = SAMPLE_RATE as usize * 2;
const MIN_PHRASE_BYTES: usize = SECOND_BYTES / 3;
const MAX_PHRASE_BYTES: usize = SECOND_BYTES * 5;
const MAX_FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * 120) / 1000;
const SILENCE_GAP: Duration = Duration::from_millis(500);

enum Backend {
    Google(String),
    Vosk(String),
}

static BACKEND: LazyLock<Option<Backend>> = LazyLock::new(|| {
    if matches!(std::env::var("VOICE_ENABLED").as_deref(), Ok("false" | "0")) {
        return None;
    }
    let read = |key| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
    read("GEMINI_API_KEY")
        .map(Backend::Google)
        .or_else(|| read("VOSK_URL").map(Backend::Vosk))
});

pub fn provider() -> Option<&'static str> {
    Some(match BACKEND.as_ref()? {
        Backend::Google(_) => "Gemini 3.1 Flash Live Preview",
        Backend::Vosk(_) => "Vosk",
    })
}

pub static NAME: LazyLock<String> = LazyLock::new(|| {
    std::env::var("VOICE_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Дима".into())
});

pub fn config() -> Config {
    let config = Config::default();
    if BACKEND.is_some() {
        // Songbird 0.6.1 discards DAVE/padding bounds before its internal VoiceTick decoder.
        // Decrypt here and decode from CoreEvent::RtpPacket, which preserves payload_offset/end_pad.
        config.decode_mode(DecodeMode::Decrypt)
    } else {
        config.decode_mode(DecodeMode::Pass)
    }
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .replace('ё', "е")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn volume_level(command: &str) -> Option<u8> {
    let request = command.strip_suffix(" пожалуйста").unwrap_or(command);
    let request = ["поставь ", "установи ", "сделай ", "выставь "]
        .iter()
        .find_map(|prefix| request.strip_prefix(prefix))
        .unwrap_or(request);
    let level = request.strip_prefix("громкость ")?;
    let level = level
        .strip_prefix("на ")
        .or_else(|| level.strip_prefix("до "))
        .unwrap_or(level);
    let level = [" процентов", " процента", " процент"]
        .iter()
        .find_map(|suffix| level.strip_suffix(suffix))
        .unwrap_or(level);
    if let Ok(value) = level.parse::<u8>() {
        return (value <= 100).then_some(value);
    }
    let small = [
        "ноль",
        "один",
        "два",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
        "десять",
        "одиннадцать",
        "двенадцать",
        "тринадцать",
        "четырнадцать",
        "пятнадцать",
        "шестнадцать",
        "семнадцать",
        "восемнадцать",
        "девятнадцать",
    ];
    if level == "сто" {
        return Some(100);
    }
    if let Some(n) = small.iter().position(|&word| word == level) {
        return Some(n as u8);
    }
    let (tens, units) = level.split_once(' ').unwrap_or((level, ""));
    let tens = [
        "двадцать",
        "тридцать",
        "сорок",
        "пятьдесят",
        "шестьдесят",
        "семьдесят",
        "восемьдесят",
        "девяносто",
    ]
    .iter()
    .position(|&word| word == tens)?;
    let units = if units.is_empty() {
        0
    } else {
        1 + small[1..10].iter().position(|&word| word == units)?
    };
    Some(((tens + 2) * 10 + units) as u8)
}

fn volume_request(command: &str) -> Option<&'static str> {
    let request = command.strip_suffix(" пожалуйста").unwrap_or(command);
    let request = request
        .strip_prefix("сделай музыку ")
        .or_else(|| request.strip_prefix("сделай "))
        .unwrap_or(request);
    match request
        .strip_prefix("чуть чуть ")
        .or_else(|| request.strip_prefix("чуть "))
        .unwrap_or(request)
    {
        "тише" | "потише" => Some("down"),
        "громче" | "погромче" => Some("up"),
        _ => None,
    }
}

fn action(text: &str, name: &str) -> Option<(&'static str, String)> {
    let words = normalize(text);
    let command = words.strip_prefix(&normalize(name))?.strip_prefix(' ')?;
    let control = match command {
        "пауза" | "поставь на паузу" => "pause",
        "продолжи" | "продолжай" | "сними с паузы" => "resume",
        "далее" | "следующий" | "следующий трек" | "пропусти" | "пропусти трек" => {
            "skip"
        }
        "стоп" | "останови музыку" => "stop",
        "включи повтор" | "повторяй трек" | "включи повтор трека" => {
            "one"
        }
        "включи повтор очереди" | "повторяй очередь" => "all",
        "выключи повтор" | "отключи повтор" => "off",
        "перемешай" | "перемешай очередь" => "shuffle",
        _ => {
            if let Some(level) = volume_level(command) {
                // Normalization strips minus signs alongside punctuation.
                if text
                    .split(['-', '−'])
                    .skip(1)
                    .any(|s| s.trim_start().starts_with(|c: char| c.is_ascii_digit()))
                {
                    return None;
                }
                return Some(("volume", level.to_string()));
            }
            if let Some(volume) = volume_request(command) {
                return Some((volume, String::new()));
            }
            let title = command.strip_prefix("включи ")?;
            if let Some(list) = title.strip_prefix("плейлист ") {
                return Some(("play_playlist", list.into()));
            }
            return Some(("play", title.strip_prefix("трек ").unwrap_or(title).into()));
        }
    };
    Some((control, String::new()))
}

fn select_tracks(player: &mut crate::player::Player, playlist: bool, name: &str) -> Result<()> {
    let lib = &player.library;
    fn unique<'a>(names: impl Iterator<Item = &'a String>, name: &str) -> Result<&'a String> {
        let mut matches = names.filter(|title| normalize(title) == name);
        let title = matches.next().context("Название не найдено")?;
        anyhow::ensure!(matches.next().is_none(), "Неоднозначное название");
        Ok(title)
    }
    let tracks = if playlist {
        lib.lists[unique(lib.lists.keys(), name)?].as_slice()
    } else {
        std::slice::from_ref(unique(lib.tracks.keys(), name)?)
    };
    anyhow::ensure!(!tracks.is_empty(), "Плейлист пуст");
    for track in tracks {
        lib.file(track)?;
    }
    player.queue.check_capacity(tracks.len() - 1)?;
    player.queue.items.pop_front();
    for track in tracks.iter().rev() {
        player.queue.items.push_front(track.clone());
    }
    Ok(())
}

type VoiceAction = (&'static str, String);
const ACTIONS: &[&str] = &[
    "pause",
    "resume",
    "skip",
    "stop",
    "one",
    "all",
    "off",
    "up",
    "down",
    "volume",
    "shuffle",
    "play",
    "play_playlist",
    "ignore",
];

fn live_setup(name: &str) -> Value {
    let instructions = format!(
        "Ты управляешь музыкой в Discord. Русская речь. Твоё имя — {name}. Вызови music ровно один раз, без ответа голосом. Определи намерение по смыслу, не требуй точных слов. Если речь не начинается с обращения по имени, просьба отрицается, неясна или это разговор, выбирай ignore. pause — временная пауза, resume — продолжить, skip — следующий трек, stop — остановить и очистить очередь, one/all/off — повтор трека/очереди/выключить повтор, volume — установить явно названную громкость level в процентах от 0 до 100, up/down — громче/тише без точного уровня, shuffle — перемешать, play/play_playlist — включить песню/плейлист с указанным названием title. Не придумывай названия."
    );
    json!({"setup":{
        "model":"models/gemini-3.1-flash-live-preview",
        "generationConfig":{"responseModalities":["AUDIO"]},
        "systemInstruction":{"parts":[{"text":instructions}]},
        "inputAudioTranscription":{},
        "realtimeInputConfig":{"automaticActivityDetection":{"prefixPaddingMs":300,"silenceDurationMs":600}},
        "tools":[{"functionDeclarations":[{
            "name":"music","description":"Choose a single music player command or ignore.",
            "parameters":{"type":"OBJECT","required":["action"],"properties":{
                "action":{"type":"STRING","enum":ACTIONS},
                "level":{"type":"INTEGER","description":"Absolute volume percentage, 0 to 100, only for volume"},
                "title":{"type":"STRING","description":"Only the song or playlist title, without the command"}
            }}
        }]}]
    }})
}

fn live_action(call: &Value, heard: &str, name: &str) -> Option<VoiceAction> {
    if call["name"] != "music" || !normalize(heard).starts_with(&format!("{} ", normalize(name))) {
        return None;
    }
    let args = &call["args"];
    let command = ACTIONS.iter().copied().find(|&a| args["action"] == a)?;
    match command {
        "ignore" => None,
        "volume" => {
            let level = args["level"].as_u64()?;
            (level <= 100).then(|| (command, level.to_string()))
        }
        "play" | "play_playlist" => {
            let title = normalize(args["title"].as_str()?);
            (!title.is_empty()).then_some((command, title))
        }
        "up" | "down" => action(heard, name)
            .filter(|(cmd, _)| *cmd == "volume")
            .or_else(|| Some((command, String::new()))),
        _ => Some((command, String::new())),
    }
}

type AudioStream = mpsc::UnboundedReceiver<Option<Vec<u8>>>;

enum Speech {
    Live(AudioStream, tokio::sync::oneshot::Receiver<Vec<u8>>),
    Recorded(Vec<u8>),
}

fn audio_frame(chunk: &[u8]) -> Message {
    Message::text(json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(chunk)}}}).to_string())
}

fn simple_control(heard: &str) -> Option<VoiceAction> {
    action(heard, &NAME)
        .filter(|(cmd, _)| matches!(*cmd, "pause" | "resume" | "up" | "down" | "volume" | "skip"))
}

fn google_request(pcm: &[u8]) -> Value {
    json!({
        "model": "gemini-transcribe-1",
        "store": false,
        "input": [{"type":"audio", "mime_type":"audio/l16;rate=16000", "data":STANDARD.encode(pcm)}],
        "generation_config": {"transcription_config": {
            "language_codes":["ru-RU"], "custom_vocabulary":[NAME.as_str(), "пауза", "продолжи", "трек", "плейлист", "повтор", "перемешай очередь"]
        }}
    })
}

fn transcript(response: &Value) -> Result<String> {
    anyhow::ensure!(
        response["status"] == "completed",
        "Google не завершил распознавание"
    );
    if let Some(text) = response["output_text"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(text.to_owned());
    }
    let mut parts = Vec::new();
    if let Some(steps) = response.get("steps").filter(|v| !v.is_null()) {
        for step in steps.as_array().context("Некорректный формат steps")? {
            if step["type"] == "model_output" {
                append_text(&step["content"], &mut parts)?;
            }
        }
    }
    if parts.is_empty() {
        append_text(&response["outputs"], &mut parts)?;
    }
    Ok(parts.join(" "))
}

fn append_text<'a>(content: &'a Value, parts: &mut Vec<&'a str>) -> Result<()> {
    if !content.is_null() {
        for part in content
            .as_array()
            .context("Некорректный формат результата Google")?
        {
            if (part["type"] == "text" || part.get("type").is_none())
                && let Some(text) = part["text"].as_str().filter(|s| !s.trim().is_empty())
            {
                parts.push(text);
            }
        }
    }
    Ok(())
}

fn prepare_audio(pcm: &mut [u8]) -> u16 {
    let samples = pcm.as_chunks_mut::<2>().0;
    let peak = samples
        .iter()
        .map(|s| i16::from_le_bytes(*s).unsigned_abs())
        .max()
        .unwrap_or(0);
    // Boost quiet Discord microphones without clipping or amplifying silence.
    if peak > 0 && peak < 12000 {
        let gain = (24000 / peak).min(8) as i16;
        for sample in samples {
            *sample = (i16::from_le_bytes(*sample) * gain).to_le_bytes();
        }
    }
    peak
}

async fn fallback(key: &str, mut pcm: Vec<u8>) -> Result<Option<VoiceAction>> {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client")
    });
    let peak = prepare_audio(&mut pcm);
    let response = CLIENT
        .post("https://generativelanguage.googleapis.com/v1beta/interactions")
        .header("x-goog-api-key", key.trim())
        .json(&google_request(&pcm))
        .timeout(Duration::from_secs(4))
        .send()
        .await?
        .error_for_status()?;

    let body: Value = response.json().await?;
    let text = transcript(&body)?;
    if text.is_empty() {
        let fields = body
            .as_object()
            .context("Нет объекта ответа Google")?
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        println!(
            "Gemini Transcribe без текста, пик PCM {peak}/32768, поля {}",
            fields.join(", ")
        );
        return Ok(None);
    }
    let command = action(&text, &NAME);
    if command.is_some() {
        println!("Команда распознана через Gemini Transcribe");
    }
    Ok(command)
}

async fn live(key: &str, audio: AudioStream) -> Result<Option<VoiceAction>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent".into_client_request()?;
    let mut token = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(key.trim())?;
    token.set_sensitive(true);
    request.headers_mut().insert("x-goog-api-key", token);
    let (socket, _) = timeout(Duration::from_secs(4), connect_async(request))
        .await
        .context("Таймаут подключения к Gemini Live")??;
    live_session(socket, audio).await
}

async fn live_session<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    mut audio: AudioStream,
) -> Result<Option<VoiceAction>> {
    socket
        .send(Message::text(live_setup(&NAME).to_string()))
        .await?;
    let mut heard = String::new();
    let mut call = None;
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut stage = "Таймаут инициализации Gemini Live";
    loop {
        let frame = match timeout_at(deadline, socket.next()).await {
            Ok(frame) => frame.context("Gemini Live disconnected")??,
            Err(_) if call.is_some() => {
                anyhow::bail!("Gemini Live не вернул расшифровку обращения");
            }
            Err(_) if !heard.is_empty() => return Ok(simple_control(&heard)),
            Err(e) => return Err(e).context(stage),
        };
        match frame {
            Message::Close(reason) => {
                anyhow::bail!(
                    "Gemini Live closed: {:?}",
                    reason.map(|r| u16::from(r.code))
                )
            }
            Message::Text(_) | Message::Binary(_) => (),
            _ => continue,
        }
        let event: Value = serde_json::from_slice(&frame.into_data())?;
        if event.get("error").is_some() {
            anyhow::bail!("Gemini Live API error {}", event["error"]["code"]);
        }
        if event.get("setupComplete").is_some() {
            loop {
                match audio.recv().await {
                    Some(Some(data)) => {
                        for chunk in data.chunks(3200) {
                            socket.send(audio_frame(chunk)).await?;
                        }
                    }
                    Some(None) => break,
                    // Disconnected speaker or overlong phrase, never act on a fragment.
                    None => return Ok(None),
                }
            }
            socket
                .send(Message::text(
                    r#"{"realtimeInput":{"audioStreamEnd":true}}"#,
                ))
                .await?;
            deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            stage = "Таймаут ответа Gemini Live после отправки звука";
            continue;
        }
        let content = &event["serverContent"];
        if let Some(text) = content["inputTranscription"]["text"].as_str() {
            heard.push_str(text);
            if simple_control(&heard).is_some() {
                deadline = deadline.min(tokio::time::Instant::now() + Duration::from_millis(1500));
            }
        }
        if let Some(calls) = event["toolCall"]["functionCalls"].as_array() {
            let [single] = calls.as_slice() else {
                return Ok(None);
            };
            if single["args"]["action"] == "ignore" {
                return Ok(None);
            }
            // A blocking tool call may never be followed by more transcript or turnComplete.
            deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
            call = Some(single.clone());
        }
        if let Some(call) = &call
            && (normalize(&heard).contains(' ')
                || content["inputTranscription"]["finished"] == true)
        {
            return Ok(live_action(call, &heard, &NAME));
        }
        if event.get("toolCallCancellation").is_some() || content["interrupted"] == true {
            return Ok(None);
        }
        if content["turnComplete"] == true {
            return Ok(simple_control(&heard));
        }
    }
}

async fn voice_action(backend: &Backend, speech: Speech) -> Result<Option<VoiceAction>> {
    match (backend, speech) {
        (Backend::Vosk(url), Speech::Recorded(pcm)) => {
            Ok(action(&recognize(url, pcm).await?, &NAME))
        }
        (Backend::Google(key), Speech::Live(audio, recording)) => match live(key, audio).await {
            Err(err) => {
                // A failed WebSocket may close before the speaker has finished.
                let Ok(pcm) = recording.await else {
                    return Ok(None);
                };
                eprintln!(
                    "Gemini Live: {err:#}. Перехожу на Gemini Transcribe ({} мс)",
                    pcm.len() / 32
                );
                fallback(key, pcm).await.context("Gemini Transcribe")
            }
            result => result,
        },
        _ => Ok(None),
    }
}

async fn recognize(url: &str, pcm: Vec<u8>) -> Result<String> {
    let (mut socket, _) = connect_async(url).await?;
    socket
        .send(Message::text(r#"{"config":{"sample_rate":16000}}"#))
        .await?;
    socket.send(Message::binary(pcm)).await?;
    let mut text = String::new();
    for final_result in [false, true] {
        if final_result {
            socket.send(Message::text(r#"{"eof" : 1}"#)).await?;
        }
        let reply = socket.next().await.context("Vosk отключён")??;
        let result: serde_json::Value = serde_json::from_slice(&reply.into_data())?;
        if let Some(words) = result["text"].as_str() {
            text.push_str(words);
            text.push(' ');
        }
    }
    Ok(text)
}

fn opus_payload(payload: &[u8], offset: usize, end_pad: usize) -> Option<&[u8]> {
    let end = payload.len().checked_sub(end_pad)?;
    let slice = payload.get(offset..end)?;
    (!slice.is_empty()).then_some(slice)
}

#[derive(Default)]
struct Phrase {
    pcm: Vec<u8>,
    last_packet: Option<Instant>,
}

impl Phrase {
    fn push(&mut self, samples: &[i16], now: Instant) {
        if samples.is_empty() {
            return;
        }
        self.last_packet = Some(now);
        // Keep an overflow marker so a long conversation cannot trigger on its tail.
        if self.pcm.len() <= MAX_PHRASE_BYTES {
            self.pcm
                .extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        }
    }

    fn take_if_silent(&mut self, now: Instant) -> Option<Option<Vec<u8>>> {
        let last = self.last_packet?;
        if now.saturating_duration_since(last) < SILENCE_GAP {
            return None;
        }
        self.last_packet = None;
        let pcm = std::mem::take(&mut self.pcm);
        Some(
            (MIN_PHRASE_BYTES..=MAX_PHRASE_BYTES)
                .contains(&pcm.len())
                .then_some(pcm),
        )
    }
}

fn audible(pcm: &[u8]) -> bool {
    // Require at least 80 ms above roughly -54 dBFS, ignoring isolated clicks.
    pcm.as_chunks::<640>()
        .0
        .iter()
        .filter(|frame| {
            let power: i64 = frame
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| i64::from(i16::from_le_bytes(*p)).pow(2))
                .sum();
            power >= 320 * 64 * 64
        })
        .take(4)
        .count()
        == 4
}

struct StreamInput {
    chunks: mpsc::UnboundedSender<Option<Vec<u8>>>,
    complete: tokio::sync::oneshot::Sender<Vec<u8>>,
    sent: usize,
}

struct Speaker {
    user: UserId,
    decoder: OpusDecoder,
    last_seq: Option<u16>,
    phrase: Phrase,
    stream: Option<StreamInput>,
    pcm_buf: [i16; MAX_FRAME_SAMPLES],
}

impl Speaker {
    fn new(user: UserId) -> Option<Self> {
        let decoder = match OpusDecoder::new(SAMPLE_RATE, OpusChannels::Mono) {
            Ok(decoder) => decoder,
            Err(e) => {
                eprintln!("Не удалось создать декодер Opus: {e}");
                return None;
            }
        };
        Some(Self {
            user,
            decoder,
            last_seq: None,
            phrase: Phrase::default(),
            stream: None,
            pcm_buf: [0; MAX_FRAME_SAMPLES],
        })
    }

    fn poll_speech(&mut self, now: Instant, google: bool) -> Option<Speech> {
        let mut start = None;
        let pcm = &self.phrase.pcm;
        if google
            && (MIN_PHRASE_BYTES..=MAX_PHRASE_BYTES).contains(&pcm.len())
            && (self.stream.is_some() || audible(pcm))
        {
            // At most five seconds of audio can enter this channel.
            let stream = self.stream.get_or_insert_with(|| {
                let (chunks, rx) = mpsc::unbounded_channel();
                let (complete, recording) = tokio::sync::oneshot::channel();
                start = Some(Speech::Live(rx, recording));
                StreamInput {
                    chunks,
                    complete,
                    sent: 0,
                }
            });
            if stream.sent < pcm.len() {
                let _ = stream.chunks.send(Some(pcm[stream.sent..].to_vec()));
                stream.sent = pcm.len();
            }
        }
        if let Some(phrase) = self.phrase.take_if_silent(now) {
            self.last_seq = None;
            if !google {
                return phrase.map(Speech::Recorded);
            }
            if let (Some(stream), Some(pcm)) = (self.stream.take(), phrase) {
                let _ = stream.complete.send(pcm);
                let _ = stream.chunks.send(None);
            }
        }
        start
    }

    fn push_rtp(
        &mut self,
        seq: u16,
        opus: &[u8],
        now: Instant,
    ) -> Result<bool, songbird::driver::opus::Error> {
        if let Some(prev) = self.last_seq
            && (seq.wrapping_sub(prev) as i16) <= 0
        {
            return Ok(false);
        }
        let samples = self.decoder.decode(opus, &mut self.pcm_buf, false)?;
        self.last_seq = Some(seq);
        self.phrase.push(&self.pcm_buf[..samples], now);
        Ok(true)
    }
}

#[derive(Clone)]
struct Listener {
    ctx: Context,
    server: Arc<Server>,
    call: Weak<Mutex<Call>>,
    speakers: Arc<Mutex<HashMap<u32, Speaker>>>,
    saw_speaking: Arc<AtomicBool>,
    saw_rtp: Arc<AtomicBool>,
    saw_unknown_ssrc: Arc<AtomicBool>,
    saw_empty_opus: Arc<AtomicBool>,
    saw_audio: Arc<AtomicBool>,
    decode_errors: Arc<AtomicU64>,
    last_command: Arc<AtomicU64>,
}

pub async fn listen(ctx: &Context, server: &Arc<Server>, call: &Arc<Mutex<Call>>) {
    let listener = Listener {
        ctx: ctx.clone(),
        server: server.clone(),
        call: Arc::downgrade(call),
        speakers: Default::default(),
        saw_speaking: Arc::new(AtomicBool::new(false)),
        saw_rtp: Arc::new(AtomicBool::new(false)),
        saw_unknown_ssrc: Arc::new(AtomicBool::new(false)),
        saw_empty_opus: Arc::new(AtomicBool::new(false)),
        saw_audio: Arc::new(AtomicBool::new(false)),
        decode_errors: Arc::new(AtomicU64::new(0)),
        last_command: Default::default(),
    };
    let mut guard = call.lock().await;
    for event in [
        CoreEvent::SpeakingStateUpdate,
        CoreEvent::ClientDisconnect,
        CoreEvent::RtpPacket,
    ] {
        guard.add_global_event(Event::Core(event), listener.clone());
    }
    drop(guard);

    println!("Голосовое прослушивание подключено (имя: {})", *NAME);

    let flusher = listener.clone();
    tokio::spawn(async move {
        let mut sequence = 0;
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            if flusher.call.upgrade().is_none() {
                break;
            }
            let now = Instant::now();
            let mut ready = Vec::new();
            {
                let mut speakers = flusher.speakers.lock().await;
                for speaker in speakers.values_mut() {
                    if let Some(speech) =
                        speaker.poll_speech(now, matches!(*BACKEND, Some(Backend::Google(_))))
                    {
                        ready.push((speaker.user, speech));
                    }
                }
            }
            for (user, speech) in ready {
                let handler = flusher.clone();
                sequence += 1;
                tokio::spawn(async move { handler.handle(user, speech, sequence).await });
            }
        }
    });
}

#[async_trait]
impl EventHandler for Listener {
    async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
        let mut speakers = self.speakers.lock().await;
        match event {
            EventContext::SpeakingStateUpdate(state) => {
                let Some(user_id) = state.user_id else {
                    if !self.saw_speaking.swap(true, Ordering::Relaxed) {
                        println!("Событие Speaking без user_id: ssrc={}", state.ssrc);
                    }
                    return None;
                };
                let user = UserId::new(user_id.0);
                if user == self.ctx.cache.current_user().id
                    || self.ctx.cache.user(user).is_some_and(|u| u.bot)
                {
                    speakers.remove(&state.ssrc);
                    return None;
                }
                if speakers.get(&state.ssrc).map(|s| s.user) != Some(user)
                    && let Some(speaker) = Speaker::new(user)
                {
                    println!(
                        "Участник Speaking: ssrc={}, user_id={}",
                        state.ssrc,
                        user.get()
                    );
                    speakers.insert(state.ssrc, speaker);
                }
            }
            EventContext::ClientDisconnect(state) => {
                speakers.retain(|_, speaker| speaker.user.get() != state.user_id.0);
            }
            EventContext::RtpPacket(data) => {
                let rtp = data.rtp();
                let ssrc = rtp.get_ssrc();
                if !self.saw_rtp.swap(true, Ordering::Relaxed) {
                    println!(
                        "Получен первый RTP-пакет: ssrc={ssrc}, len={}, offset={}, end_pad={}",
                        rtp.payload().len(),
                        data.payload_offset,
                        data.payload_end_pad
                    );
                }
                let Some(speaker) = speakers.get_mut(&ssrc) else {
                    if !self.saw_unknown_ssrc.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "RTP-пакет от неизвестного ssrc={ssrc} (SpeakingStateUpdate не получен)"
                        );
                    }
                    return None;
                };
                let Some(opus) =
                    opus_payload(rtp.payload(), data.payload_offset, data.payload_end_pad)
                else {
                    if !self.saw_empty_opus.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "Пустой или неверный Opus-срез: ssrc={ssrc}, len={}, offset={}, end_pad={}",
                            rtp.payload().len(),
                            data.payload_offset,
                            data.payload_end_pad
                        );
                    }
                    return None;
                };
                let seq: u16 = rtp.get_sequence().into();
                match speaker.push_rtp(seq, opus, Instant::now()) {
                    Ok(true) => {
                        if !self.saw_audio.swap(true, Ordering::Relaxed) {
                            println!("Получен декодированный аудиопоток из голосового канала");
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let count = self.decode_errors.fetch_add(1, Ordering::Relaxed);
                        if count == 0 || (count + 1).is_multiple_of(50) {
                            eprintln!("Ошибка декодирования Opus (всего {}): {e}", count + 1);
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }
}

impl Listener {
    async fn handle(&self, user: UserId, speech: Speech, sequence: u64) {
        static LIVE: Semaphore = Semaphore::const_new(3);
        static LOCAL: Semaphore = Semaphore::const_new(1);
        let limit = if matches!(speech, Speech::Live(..)) {
            &LIVE
        } else {
            &LOCAL
        };
        let Ok(Ok(permit)) = timeout(Duration::from_secs(1), limit.acquire()).await else {
            return;
        };
        let Some(backend) = BACKEND.as_ref() else {
            return;
        };
        let service = provider().unwrap();
        let result = match timeout(Duration::from_secs(15), voice_action(backend, speech)).await {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => {
                eprintln!("Не удалось распознать речь через {service}: {e:#}");
                return;
            }
            Err(_) => {
                eprintln!("Таймаут распознавания речи через {service}");
                return;
            }
        };
        drop(permit);
        let Some((command, argument)) = result else {
            return;
        };
        let s = &self.server;
        let mut player = s.state.lock().await;
        if !s
            .voice
            .get(s.id)
            .is_some_and(|call| self.call.ptr_eq(&Arc::downgrade(&call)))
        {
            return;
        }
        if let Err(e) = voice_channel(&self.ctx, s, user).await {
            eprintln!("Голосовая команда {command} отклонена: {e:#}");
            return;
        }
        // A delayed response must not undo a newer command in this call.
        if self.last_command.load(Ordering::Relaxed) >= sequence {
            return;
        }
        let result = if matches!(command, "play" | "play_playlist") {
            match select_tracks(&mut player, command == "play_playlist", &argument) {
                Ok(()) => player.start(s).await,
                Err(err) => Err(err),
            }
        } else if command == "volume" {
            argument
                .parse::<u8>()
                .context("Неверная громкость")
                .and_then(|level| player.set_volume(level))
        } else {
            player.control(s, command).await
        };
        match result {
            Ok(()) => {
                self.last_command.store(sequence, Ordering::Relaxed);
                println!("Голосовая команда выполнена: {command}");
                player.refresh(s).await;
            }
            Err(e) => eprintln!("Голосовая команда {command} не выполнена: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use songbird::driver::opus::{Application, Encoder};

    #[tokio::test]
    async fn uses_final_transcript_instead_of_partial_guess() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::text(r#"{"config":{"sample_rate":16000}}"#)
            );
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::binary(vec![1, 0])
            );
            socket
                .send(Message::text(r#"{"partial":"дима пауза"}"#))
                .await
                .unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::text(r#"{"eof" : 1}"#)
            );
            socket
                .send(Message::text(r#"{"text":"дима продолжи"}"#))
                .await
                .unwrap();
        });
        let result = recognize(&url, vec![1, 0]).await.unwrap();
        server.await.unwrap();
        assert_eq!(action(&result, "Дима"), Some(("resume", String::new())));
    }

    #[tokio::test]
    async fn live_bounds_wait_for_late_transcript() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        for addressed in [true, false] {
            let (client, server) = tokio::io::duplex(8192);
            let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let call =
                json!({"toolCall":{"functionCalls":[{"name":"music","args":{"action":"pause"}}]}});
            server.send(Message::text(call.to_string())).await.unwrap();
            if addressed {
                let transcript = json!({"serverContent":{"inputTranscription":{"text":format!("{}, пауза", *NAME)}}});
                server
                    .send(Message::text(transcript.to_string()))
                    .await
                    .unwrap();
            }
            let result = timeout(
                Duration::from_secs(2),
                live_session(client, mpsc::unbounded_channel().1),
            )
            .await
            .unwrap();
            if addressed {
                assert_eq!(result.unwrap().unwrap().0, "pause");
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn live_sends_audio_before_end_and_handles_missing_tool() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (client, server) = tokio::io::duplex(65536);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move { live_session(client, rx).await });
        timeout(Duration::from_secs(3), async {
            let init = server.next().await.unwrap().unwrap();
            let setup: Value = serde_json::from_slice(&init.into_data()).unwrap();
            assert_eq!(setup["setup"]["model"], "models/gemini-3.1-flash-live-preview");
            assert!(setup["setup"]["inputAudioTranscription"].is_object());
            server.send(Message::text(r#"{"setupComplete":{}}"#)).await.unwrap();
            tx.send(Some(vec![1, 2])).unwrap();
            assert_eq!(server.next().await.unwrap().unwrap(), audio_frame(&[1,2]));
            tx.send(None).unwrap();
            assert_eq!(server.next().await.unwrap().unwrap(), Message::text(r#"{"realtimeInput":{"audioStreamEnd":true}}"#));
            let event = json!({"serverContent":{"inputTranscription":{"text":format!("{}, пауза", *NAME)}}});
            server.send(Message::text(event.to_string())).await.unwrap();
            assert_eq!(task.await.unwrap().unwrap().unwrap().0,"pause");
        }).await.unwrap();
    }

    #[test]
    fn google_transcribes_only_completed_outputs() {
        let request = google_request(&[1, 0]);
        assert_eq!(request["store"], false);
        assert_eq!(request["input"][0]["data"], "AQA=");
        let mut reply = json!({"status":"completed","steps":[
            {"type":"user_input","content":[{"type":"audio"}]},
            {"type":"model_output","content":[{"type":"text","text":"Дима, пауза!"}]}
        ]});
        assert_eq!(
            action(&transcript(&reply).unwrap(), "Дима"),
            Some(("pause", String::new()))
        );
        reply["status"] = json!("in_progress");
        assert!(transcript(&reply).is_err());
    }

    #[test]
    fn completed_transcriptions_without_steps() {
        for reply in [
            json!({"status":"completed","output_text":"Дима, пауза"}),
            json!({"status":"completed","outputs":[{"type":"text","text":"Дима, пауза"}]}),
        ] {
            assert_eq!(transcript(&reply).unwrap(), "Дима, пауза");
        }
        for reply in [
            json!({"status":"completed"}),
            json!({"status":"completed","steps":null,"outputs":[]}),
            json!({"status":"completed","steps":[{"type":"user_input","content":[{"type":"text","text":"Дима, стоп"}]}]}),
        ] {
            assert!(transcript(&reply).unwrap().is_empty());
        }
        assert!(transcript(&json!({"status":"completed","steps":42})).is_err());
    }

    #[test]
    fn quiet_audio_is_boosted_without_clipping() {
        for (input, expected) in [
            (0i16, 0i16),
            (-100, -800),
            (11000, 22000),
            (i16::MIN, i16::MIN),
        ] {
            let mut pcm = input.to_le_bytes();
            assert_eq!(prepare_audio(&mut pcm), input.unsigned_abs());
            assert_eq!(i16::from_le_bytes(pcm), expected);
        }
    }

    #[tokio::test]
    async fn streams_before_silence_and_aborts_overflow() {
        let mut speaker = Speaker::new(UserId::new(1)).unwrap();
        let now = Instant::now();
        for overflow in [false, true] {
            speaker.phrase.push(&[512; 6000], now);
            let Some(Speech::Live(mut rx, recording)) = speaker.poll_speech(now, true) else {
                panic!()
            };
            assert_eq!(rx.try_recv().unwrap().unwrap().len(), 12000);
            speaker.phrase.push(&[2; 320], now);
            assert!(speaker.poll_speech(now, true).is_none());
            assert_eq!(rx.try_recv().unwrap().unwrap().len(), 640);
            if overflow {
                speaker.phrase.push(&vec![1; MAX_PHRASE_BYTES / 2], now);
            }
            assert!(speaker.poll_speech(now + SILENCE_GAP, true).is_none());
            assert_eq!(rx.recv().await, (!overflow).then_some(None));
            assert_eq!(recording.await.is_ok(), !overflow);
        }
    }

    #[test]
    fn rejects_silence_and_clicks() {
        let mut pcm = vec![0; 12000];
        assert!(!audible(&pcm));
        pcm[..200].fill(127);
        assert!(!audible(&pcm));
        pcm[..3000].fill(127);
        assert!(audible(&pcm));
    }

    #[test]
    fn fallback_only_accepts_direct_controls() {
        assert_eq!(
            simple_control(&format!("{}, пауза", *NAME)).unwrap().0,
            "pause"
        );
        for words in ["стоп", "пауза не нужна", "включи песню"] {
            assert!(simple_control(&format!("{}, {words}", *NAME)).is_none());
        }
        assert!(simple_control("пауза").is_none());
    }

    #[test]
    fn exact_volume_accepts_numbers_and_words() {
        for (request, level) in [
            ("громкость 0%", "0"),
            ("поставь громкость на сорок процентов", "40"),
            ("установи громкость сто", "100"),
            ("громкость двадцать пять процентов", "25"),
            ("громкость 35", "35"),
        ] {
            assert_eq!(
                action(&format!("Дима, {request}"), "Дима"),
                Some(("volume", level.into()))
            );
        }
        assert!(action("Дима, громкость 101", "Дима").is_none());
        assert!(action("Дима, громкость -5", "Дима").is_none());
        assert!(action("громкость 30", "Дима").is_none());
        let mut call = json!({"name":"music","args":{"action":"volume","level":43}});
        assert_eq!(
            live_action(&call, "Дима, музыку на 43 процента", "Дима"),
            Some(("volume", "43".into()))
        );
        for invalid in [json!(-1), json!(101), json!(null), json!(1.5)] {
            call["args"]["level"] = invalid;
            assert!(live_action(&call, "Дима, громкость", "Дима").is_none());
        }
    }

    #[test]
    fn live_requires_addressed_allowlisted_call() {
        let mut call = json!({"name":"music","args":{"action":"down"}});
        assert_eq!(
            live_action(&call, "Дима, я собеседника не слышу, убавь немного", "Дима")
                .unwrap()
                .0,
            "down"
        );
        assert!(live_action(&call, "Убавь немного", "Дима").is_none());
        for cmd in ["delete", "ignore", "play"] {
            call["args"]["action"] = json!(cmd);
            assert!(live_action(&call, "Дима, включи", "Дима").is_none());
        }
        call["args"]["title"] = json!("Ёлки");
        assert_eq!(
            live_action(&call, "Дима, поставь Ёлки", "Дима").unwrap(),
            ("play", "елки".into())
        );
    }

    #[test]
    fn requires_full_addressed_command() {
        assert_eq!(
            action("дима пауза ", "Дима"),
            Some(("pause", String::new()))
        );
        assert_eq!(
            action("лира продолжи", "Лира"),
            Some(("resume", String::new()))
        );
        for text in ["пауза", "дима не пауза", "дима пауза потом", "лира пауза"]
        {
            assert_eq!(action(text, "дима"), None);
        }
    }

    #[test]
    fn addressed_controls_and_library_selection() {
        for (phrase, expected) in [
            ("следующий трек", "skip"),
            ("стоп", "stop"),
            ("включи повтор", "one"),
            ("включи повтор очереди", "all"),
            ("выключи повтор", "off"),
            ("сделай потише", "down"),
            ("сделай музыку чуть-чуть потише, пожалуйста", "down"),
            ("чуть громче", "up"),
            ("погромче", "up"),
            ("перемешай очередь", "shuffle"),
        ] {
            assert_eq!(
                action(&format!("Дима, {phrase}!"), "Дима").unwrap().0,
                expected
            );
        }
        let mut p = crate::player::Player::default();
        p.library.tracks.insert("Ёлки".into(), "1.mp3".into());
        p.library.tracks.insert("Море".into(), "2.wav".into());
        p.library.append("Мой микс", "Ёлки").unwrap();
        p.library.append("Мой микс", "Море").unwrap();
        p.queue.items = ["старый".into(), "потом".into()].into();
        let (cmd, title) = action("Дима, включи плейлист «Мой микс»", "Дима").unwrap();
        assert_eq!(cmd, "play_playlist");
        select_tracks(&mut p, true, &title).unwrap();
        assert_eq!(p.queue.items, ["Ёлки", "Море", "потом"]);
        let (cmd, title) = action("Дима, включи елки.", "Дима").unwrap();
        assert_eq!(cmd, "play");
        select_tracks(&mut p, false, &title).unwrap();
        p.library.tracks.insert("Елки!".into(), "3.wav".into());
        assert!(select_tracks(&mut p, false, &title).is_err());
        assert_eq!(p.queue.items, ["Ёлки", "Море", "потом"]);
    }

    #[test]
    fn finishes_once_after_silence_and_discards_long_speech() {
        let start = Instant::now();
        let mut phrase = Phrase::default();
        for (ticks, should_emit) in [(20, true), (251, false)] {
            for i in 0..ticks {
                phrase.push(&[1; 320], start + Duration::from_millis(i * 20));
            }
            let last = start + Duration::from_millis((ticks - 1) * 20);
            assert!(
                phrase
                    .take_if_silent(last + SILENCE_GAP - Duration::from_millis(1))
                    .is_none()
            );
            assert_eq!(
                phrase
                    .take_if_silent(last + SILENCE_GAP)
                    .map(|p| p.is_some()),
                Some(should_emit)
            );
            assert!(phrase.take_if_silent(last + SILENCE_GAP * 2).is_none());
        }
    }

    #[test]
    fn strips_extension_and_dave_trailer_before_decoding() {
        assert!(opus_payload(&[], 0, 0).is_none());
        assert!(opus_payload(&[1, 2, 3], 3, 0).is_none());
        assert!(opus_payload(&[1, 2, 3], 0, 4).is_none());
        assert!(opus_payload(&[1, 2, 3], 2, 2).is_none());

        let mut encoder = Encoder::new(SAMPLE_RATE, OpusChannels::Mono, Application::Voip).unwrap();
        let pcm_in: Vec<i16> = (0..320).map(|i| ((i * 127) % 1000) as i16).collect();
        let mut packet = vec![0xAA; 8]; // Simulated RTP extension header.
        let encoded = encoder.encode_vec(&pcm_in, 256).unwrap();
        packet.extend_from_slice(&encoded);
        packet.extend_from_slice(&[0u8; 8]); // Simulated DAVE auth tag.
        packet.extend_from_slice(&[0x0b, 0xfa, 0xfa]); // Size + DAVE magic marker.

        let opus = opus_payload(&packet, 8, 11).unwrap();
        assert_eq!(opus, encoded.as_slice());

        let mut speaker = Speaker::new(UserId::new(1)).unwrap();
        let now = Instant::now();
        assert!(speaker.push_rtp(10, opus, now).unwrap());
        // Duplicate sequence numbers are ignored.
        assert!(!speaker.push_rtp(10, opus, now).unwrap());
        assert_eq!(speaker.phrase.pcm.len(), 320 * 2);
    }
}
