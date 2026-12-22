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
    sync::{Mutex, Semaphore},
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
        Backend::Google(_) => "Gemini 4 Live",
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
        "потише" | "тише" | "сделай потише" => "down",
        "погромче" | "громче" | "сделай погромче" => "up",
        "перемешай" | "перемешай очередь" => "shuffle",
        _ => {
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
    "shuffle",
    "play",
    "play_playlist",
    "ignore",
];

fn live_setup(name: &str) -> Value {
    let instructions = format!(
        "Ты управляешь музыкой в Discord. Русская речь. Твоё имя — {name}. Вызови music ровно один раз, без ответа голосом. Определи намерение по смыслу, не требуй точных слов. Если речь не начинается с обращения по имени, просьба отрицается, неясна или это разговор, выбирай ignore. pause — временная пауза, resume — продолжить, skip — следующий трек, stop — остановить и очистить очередь, one/all/off — повтор трека/очереди/выключить повтор, up/down — громче/тише, shuffle — перемешать, play/play_playlist — включить песню/плейлист с указанным названием title. Не придумывай названия."
    );
    json!({"setup":{
        "model":"models/gemini-4-live",
        "generationConfig":{"responseModalities":["AUDIO"]},
        "systemInstruction":{"parts":[{"text":instructions}]},
        "inputAudioTranscription":{"languageCodes":["ru-RU"],"customVocabulary":[name,"пауза","музыку","потише"]},
        "realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}},
        "tools":[{"functionDeclarations":[{
            "name":"music","description":"Choose a single music player command or ignore.",
            "behavior":"BLOCKING",
            "parameters":{"type":"OBJECT","required":["action"],"properties":{
                "action":{"type":"STRING","enum":ACTIONS},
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
        "play" | "play_playlist" => {
            let title = normalize(args["title"].as_str()?);
            (!title.is_empty()).then_some((command, title))
        }
        _ => Some((command, String::new())),
    }
}

async fn live(key: &str, pcm: &[u8]) -> Result<Option<VoiceAction>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent".into_client_request()?;
    let mut token = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(key.trim())?;
    token.set_sensitive(true);
    request.headers_mut().insert("x-goog-api-key", token);
    let (socket, _) = timeout(Duration::from_secs(4), connect_async(request))
        .await
        .context("Таймаут подключения к Gemini Live")??;
    live_session(socket, pcm).await
}

async fn live_session<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    pcm: &[u8],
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
                eprintln!("Gemini Live пропустил команду без подтверждённого обращения");
                return Ok(None);
            }
            Err(e) => return Err(e).context(stage),
        };
        match frame {
            Message::Close(reason) => {
                anyhow::bail!("Gemini Live closed: {:?}", reason.map(|r| r.code))
            }
            Message::Text(_) | Message::Binary(_) => (),
            _ => continue,
        }
        let event: Value = serde_json::from_slice(&frame.into_data())?;
        if event.get("error").is_some() {
            anyhow::bail!("Gemini Live API error {}", event["error"]["code"]);
        }
        if event.get("setupComplete").is_some() {
            socket
                .send(Message::text(r#"{"realtimeInput":{"activityStart":{}}}"#))
                .await?;
            // Give Live enough silence to recognize both ends of a short command.
            for chunk in [0u8; 9600]
                .chunks(3200)
                .chain(pcm.chunks(3200))
                .chain([0u8; 25600].chunks(3200))
            {
                let audio = json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(chunk)}}});
                socket.send(Message::text(audio.to_string())).await?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            socket
                .send(Message::text(r#"{"realtimeInput":{"activityEnd":{}}}"#))
                .await?;
            deadline = tokio::time::Instant::now() + Duration::from_secs(7);
            stage = "Таймаут ответа Gemini Live после отправки звука";
            continue;
        }
        let content = &event["serverContent"];
        if let Some(text) = content["inputTranscription"]["text"].as_str() {
            heard.push_str(text);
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
        if content["turnComplete"] == true || event.get("toolCallCancellation").is_some() {
            return Ok(None);
        }
    }
}

async fn voice_action(backend: &Backend, pcm: Vec<u8>) -> Result<Option<VoiceAction>> {
    match backend {
        Backend::Vosk(url) => Ok(action(&recognize(url, pcm).await?, &NAME)),
        Backend::Google(key) => live(key, &pcm).await,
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

struct Speaker {
    user: UserId,
    decoder: OpusDecoder,
    last_seq: Option<u16>,
    phrase: Phrase,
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
            pcm_buf: [0; MAX_FRAME_SAMPLES],
        })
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
                    if let Some(maybe_pcm) = speaker.phrase.take_if_silent(now) {
                        speaker.last_seq = None;
                        if let Some(pcm) = maybe_pcm {
                            ready.push((speaker.user, pcm));
                        }
                    }
                }
            }
            for (user, pcm) in ready {
                let handler = flusher.clone();
                tokio::spawn(async move { handler.handle(user, pcm).await });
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
    async fn handle(&self, user: UserId, pcm: Vec<u8>) {
        static LIMIT: Semaphore = Semaphore::const_new(1);
        let Ok(Ok(permit)) = timeout(Duration::from_secs(1), LIMIT.acquire()).await else {
            return;
        };
        let Some(backend) = BACKEND.as_ref() else {
            return;
        };
        let service = provider().unwrap();
        println!(
            "Фраза отправлена в {service} ({:.2} с)",
            pcm.len() as f32 / SECOND_BYTES as f32
        );
        let result = match timeout(Duration::from_secs(12), voice_action(backend, pcm)).await {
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
        let Some((command, title)) = result else {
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
        let result = if matches!(command, "play" | "play_playlist") {
            match select_tracks(&mut player, command == "play_playlist", &title) {
                Ok(()) => player.start(s).await,
                Err(err) => Err(err),
            }
        } else {
            player.control(s, command).await
        };
        match result {
            Ok(()) => {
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
            let result = timeout(Duration::from_secs(2), live_session(client, &[]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result, addressed.then(|| ("pause", String::new())));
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
