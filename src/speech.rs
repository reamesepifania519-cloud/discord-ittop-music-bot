use crate::{Server, voice_channel};
use anyhow::{Context as _, Result};
use futures_util::{SinkExt, StreamExt};
use serenity::{
    all::{Context, UserId},
    async_trait,
};
use songbird::{
    Call, Config, CoreEvent, Event, EventContext, EventHandler,
    driver::{Channels, DecodeConfig, DecodeMode, SampleRate},
};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::timeout,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub static URL: LazyLock<Option<String>> =
    LazyLock::new(|| std::env::var("VOSK_URL").ok().filter(|s| !s.is_empty()));

pub static NAME: LazyLock<String> = LazyLock::new(|| {
    std::env::var("VOICE_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Дима".into())
});

pub fn config() -> Config {
    let config = Config::default();
    if URL.is_some() {
        config.decode_mode(DecodeMode::Decode(DecodeConfig::new(
            Channels::Mono,
            SampleRate::Hz16000,
        )))
    } else {
        config.decode_mode(DecodeMode::Pass)
    }
}

fn action(text: &str, name: &str) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return None;
    }
    match text
        .trim()
        .to_lowercase()
        .strip_prefix(&name)?
        .strip_prefix(' ')?
    {
        "пауза" | "поставь на паузу" => Some("pause"),
        "продолжи" | "продолжай" => Some("resume"),
        _ => None,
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

#[derive(Default)]
struct Phrase {
    pcm: Vec<u8>,
    silence: u8,
}

impl Phrase {
    fn push(&mut self, audio: Option<&[i16]>) -> Option<Vec<u8>> {
        const SECOND: usize = 16000 * 2;
        if let Some(samples) = audio {
            self.silence = 0;
            // Keep an overflow marker so a long conversation cannot trigger on its tail.
            if self.pcm.len() <= SECOND * 5 {
                self.pcm
                    .extend(samples.iter().flat_map(|s| s.to_le_bytes()));
            }
        } else if !self.pcm.is_empty() {
            self.silence += 1;
            if self.silence == 20 {
                let pcm = std::mem::take(&mut self.pcm);
                return (SECOND / 3..=SECOND * 5)
                    .contains(&pcm.len())
                    .then_some(pcm);
            }
        }
        None
    }
}

#[derive(Clone)]
struct Listener {
    ctx: Context,
    server: Arc<Server>,
    call: Weak<Mutex<Call>>,
    speakers: Arc<Mutex<HashMap<u32, (UserId, Phrase)>>>,
}

pub async fn listen(ctx: &Context, server: &Arc<Server>, call: &Arc<Mutex<Call>>) {
    let listener = Listener {
        ctx: ctx.clone(),
        server: server.clone(),
        call: Arc::downgrade(call),
        speakers: Default::default(),
    };
    let mut call = call.lock().await;
    for event in [
        CoreEvent::SpeakingStateUpdate,
        CoreEvent::ClientDisconnect,
        CoreEvent::VoiceTick,
    ] {
        call.add_global_event(Event::Core(event), listener.clone());
    }
}

#[async_trait]
impl EventHandler for Listener {
    async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
        let mut speakers = self.speakers.lock().await;
        match event {
            EventContext::SpeakingStateUpdate(state) => {
                let user = UserId::new(state.user_id?.0);
                if speakers.get(&state.ssrc).map(|s| s.0) != Some(user) {
                    speakers.insert(state.ssrc, (user, Phrase::default()));
                }
            }
            EventContext::ClientDisconnect(state) => {
                speakers.retain(|_, (id, _)| id.get() != state.user_id.0);
            }
            EventContext::VoiceTick(tick) => {
                for (ssrc, (user, phrase)) in speakers.iter_mut() {
                    let audio = tick
                        .speaking
                        .get(ssrc)
                        .and_then(|v| v.decoded_voice.as_deref());
                    if let Some(pcm) = phrase.push(audio) {
                        let listener = self.clone();
                        let user = *user;
                        tokio::spawn(async move { listener.handle(user, pcm).await });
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
        let Some(url) = URL.as_deref() else { return };
        let text = match timeout(Duration::from_secs(4), recognize(url, pcm)).await {
            Ok(Ok(text)) => text,
            _ => {
                eprintln!("Не удалось распознать речь через Vosk");
                return;
            }
        };
        drop(permit);
        let Some(command) = action(&text, &NAME) else {
            return;
        };
        let s = &self.server;
        let mut player = s.state.lock().await;
        if s.voice
            .get(s.id)
            .is_some_and(|call| self.call.ptr_eq(&Arc::downgrade(&call)))
            && voice_channel(&self.ctx, s, user).await.is_ok()
            && player.control(s, command).await.is_ok()
        {
            player.refresh(s).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(action(&result, "Дима"), Some("resume"));
    }

    #[test]
    fn requires_full_addressed_command() {
        assert_eq!(action("дима пауза ", "Дима"), Some("pause"));
        assert_eq!(action("лира продолжи", "Лира"), Some("resume"));
        for text in ["пауза", "дима не пауза", "дима пауза потом", "лира пауза"]
        {
            assert_eq!(action(text, "дима"), None);
        }
    }

    #[test]
    fn finishes_once_after_silence_and_discards_long_speech() {
        let mut phrase = Phrase::default();
        for ticks in [20, 251] {
            for _ in 0..ticks {
                assert!(phrase.push(Some(&[1; 320])).is_none());
            }
            for _ in 0..19 {
                assert!(phrase.push(None).is_none());
            }
            assert_eq!(phrase.push(None).is_some(), ticks == 20);
            assert!(phrase.push(None).is_none());
        }
    }
}
