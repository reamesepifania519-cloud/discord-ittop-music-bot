use crate::library::Library;
use anyhow::{Context as _, Result, ensure};
use rand::seq::SliceRandom;
use serenity::{all::*, async_trait};
use songbird::{
    Songbird,
    events::{Event, EventContext, EventData, TrackEvent},
    tracks::{Track, TrackHandle},
};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::Mutex;

#[derive(Default, Copy, Clone, PartialEq, Debug)]
pub enum Repeat {
    #[default]
    Off,
    One,
    All,
}

#[derive(Default)]
pub struct Queue {
    pub items: VecDeque<String>,
    pub repeat: Repeat,
}
impl Queue {
    pub fn check_capacity(&self, count: usize) -> Result<()> {
        ensure!(
            self.items.len() + count <= 500,
            "В очереди может быть до 500 треков"
        );
        Ok(())
    }

    fn shuffle(&mut self) {
        if let Some((_, rest)) = self.items.make_contiguous().split_first_mut() {
            rest.shuffle(&mut rand::rng());
        }
    }

    fn advance(&mut self, skip: bool, failed: bool) {
        if self.repeat == Repeat::One && !skip && !failed {
            return;
        }
        if let Some(item) = self.items.pop_front()
            && self.repeat == Repeat::All
            && !failed
        {
            self.items.push_back(item)
        }
    }
}

#[derive(Default)]
pub struct Player {
    pub library: Library,
    pub queue: Queue,
    handle: Option<TrackHandle>,
    paused: bool,
    volume: u8,
    generation: u64,
    panel: Option<(ChannelId, MessageId)>,
}

pub struct Server {
    pub id: GuildId,
    pub storage: crate::storage::Storage,
    pub voice: Arc<Songbird>,
    pub http: Arc<Http>,
    pub state: Mutex<Player>,
}

#[derive(Clone)]
struct Finished {
    server: Arc<Server>,
    generation: u64,
}
#[async_trait]
impl songbird::EventHandler for Finished {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        // Songbird also emits End on failure. Handle both paths exactly once.
        let failed = matches!(ctx, EventContext::Track(states) if states.iter().any(|(state,_)| matches!(state.playing, songbird::tracks::PlayMode::Errored(_))));
        let event = self.clone();
        tokio::spawn(async move {
            let server = event.server;
            let mut p = server.state.lock().await;
            // A skip or stop may have already replaced this track.
            if p.generation != event.generation {
                return;
            }
            p.queue.advance(false, failed);
            if let Err(e) = p.start(&server).await {
                eprintln!("Playback: {e}")
            }
            p.refresh(&server).await;
        });
        None
    }
}

impl Player {
    pub fn new(library: Library) -> Self {
        Self {
            library,
            volume: 100,
            ..Default::default()
        }
    }
    pub fn active(&self) -> bool {
        self.handle.is_some()
    }
    pub async fn start(&mut self, server: &Arc<Server>) -> Result<()> {
        self.generation += 1;
        self.paused = false;
        if let Some(old) = self.handle.take() {
            let _ = old.stop();
        }
        let Some(title) = self.queue.items.front() else {
            self.queue.repeat = Repeat::Off;
            self.volume = 100;
            let _ = server.voice.remove(server.id).await;
            return Ok(());
        };
        let file = self.library.file(title)?;
        let call = server.voice.get(server.id).context("Бот отключён")?;
        let mut track =
            Track::new(server.storage.input(file)).volume(f32::from(self.volume) / 100.0);

        track.events.add_event(
            EventData::new(
                Event::Track(TrackEvent::End),
                Finished {
                    server: server.clone(),
                    generation: self.generation,
                },
            ),
            Default::default(),
        );
        self.handle = Some(call.lock().await.play_only(track));
        Ok(())
    }

    pub fn set_volume(&mut self, volume: u8) -> Result<()> {
        ensure!(volume <= 100, "Громкость должна быть от 0 до 100");
        self.handle
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Очередь пуста"))?
            .set_volume(f32::from(volume) / 100.0)
            .map_err(|_| anyhow::anyhow!("Трек уже завершён"))?;
        self.volume = volume;
        Ok(())
    }

    pub async fn control(&mut self, server: &Arc<Server>, action: &str) -> Result<()> {
        ensure!(self.active(), "Очередь пуста");
        match action {
            "pause" | "resume" | "toggle" => {
                let pause = action == "pause" || (action == "toggle" && !self.paused);
                let track = self.handle.as_ref().unwrap();
                if pause { track.pause() } else { track.play() }
                    .map_err(|_| anyhow::anyhow!("Трек уже завершён"))?;
                self.paused = pause;
            }
            "shuffle" => self.queue.shuffle(),
            "up" | "down" => {
                let volume = if action == "up" {
                    (self.volume + 10).min(100)
                } else {
                    self.volume.saturating_sub(10)
                };
                self.set_volume(volume)?;
            }
            "skip" | "stop" => {
                if action == "stop" {
                    self.queue.items.clear();
                } else {
                    self.queue.advance(true, false)
                }
                self.start(server).await?;
            }
            "off" => self.queue.repeat = Repeat::Off,
            "one" => self.queue.repeat = Repeat::One,
            "all" => self.queue.repeat = Repeat::All,
            "cycle" => {
                self.queue.repeat = match self.queue.repeat {
                    Repeat::Off => Repeat::One,
                    Repeat::One => Repeat::All,
                    Repeat::All => Repeat::Off,
                }
            }
            _ => anyhow::bail!("Неизвестное действие"),
        }
        Ok(())
    }

    fn view(&self) -> (CreateEmbed, Vec<CreateActionRow>) {
        let Some(title) = self.queue.items.front() else {
            return (
                CreateEmbed::new()
                    .title("Очередь пуста")
                    .description("Добавьте музыку через /play или /play_playlist")
                    .colour(0x5865f2),
                vec![],
            );
        };
        let mode = match self.queue.repeat {
            Repeat::Off => "выкл.",
            Repeat::One => "трек",
            Repeat::All => "очередь",
        };
        let mut next = self
            .queue
            .items
            .iter()
            .skip(1)
            .take(6)
            .enumerate()
            .map(|(i, t)| format!("{}. {t}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        if next.is_empty() {
            next = "—".into()
        }
        let embed = CreateEmbed::new()
            .colour(0x5865f2)
            .title(if self.paused {
                "⏸ Пауза"
            } else {
                "🎶 Сейчас играет"
            })
            .description(title)
            .field(
                format!("Далее · {}", self.queue.items.len() - 1),
                next,
                false,
            )
            .footer(CreateEmbedFooter::new(
                if let Some(provider) = crate::speech::provider() {
                    format!(
                        "Громкость {}% · Повтор · {mode} · Распознавание речи через {provider} · «{}, пауза»",
                        self.volume, *crate::speech::NAME
                    )
                } else {
                    format!("Повтор · {mode}")
                },
            ));
        let button = |id, label, style| CreateButton::new(id).label(label).style(style);
        let row = CreateActionRow::Buttons(vec![
            button(
                "toggle",
                if self.paused {
                    "▶ Продолжить"
                } else {
                    "⏸ Пауза"
                },
                ButtonStyle::Primary,
            ),
            button("skip", "⏭ Далее", ButtonStyle::Secondary),
            button(
                "cycle",
                "🔁 Повтор",
                if self.queue.repeat == Repeat::Off {
                    ButtonStyle::Secondary
                } else {
                    ButtonStyle::Success
                },
            ),
            button("stop", "⏹ Стоп", ButtonStyle::Danger),
        ]);
        (embed, vec![row])
    }

    pub fn is_panel(&self, id: MessageId) -> bool {
        self.panel.is_some_and(|(_, m)| m == id)
    }
    pub async fn show(&mut self, s: &Server, ch: ChannelId) -> Result<()> {
        let (embed, buttons) = self.view();
        let msg = ch
            .send_message(
                &s.http,
                CreateMessage::new().embed(embed).components(buttons),
            )
            .await?;
        if let Some((channel, id)) = self.panel.replace((ch, msg.id)) {
            let _ = channel
                .edit_message(
                    &s.http,
                    id,
                    EditMessage::new()
                        .components(vec![])
                        .embed(CreateEmbed::new().title("Панель перенесена")),
                )
                .await;
        }
        Ok(())
    }
    pub async fn refresh(&mut self, s: &Server) {
        if let Some((ch, id)) = self.panel {
            let (embed, buttons) = self.view();
            if let Err(e) = ch
                .edit_message(
                    &s.http,
                    id,
                    EditMessage::new().embed(embed).components(buttons),
                )
                .await
            {
                eprintln!("Panel: {e}");
                self.panel = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shuffle_keeps_current_and_all_pending_tracks() {
        let mut q = Queue {
            items: ["X", "A", "B", "C"].map(String::from).into(),
            ..Default::default()
        };
        q.shuffle();
        assert_eq!(q.items.pop_front().unwrap(), "X");
        q.items.make_contiguous().sort();
        assert_eq!(q.items, ["A", "B", "C"]);
        assert!(q.check_capacity(497).is_ok());
        assert!(q.check_capacity(498).is_err());
    }

    #[test]
    fn looping() {
        let mut q = Queue {
            items: ["A".into(), "B".into()].into(),
            repeat: Repeat::One,
        };
        q.advance(false, false);
        assert_eq!(q.items[0], "A");
        q.advance(true, false);
        assert_eq!(q.items[0], "B");
        q.items.push_back("C".into());
        q.repeat = Repeat::All;
        q.advance(false, false);
        assert_eq!(q.items, ["C", "B"]);
        q.advance(false, true);
        assert_eq!(q.items, ["B"]);
        q.repeat = Repeat::Off;
        q.advance(false, false);
        assert!(q.items.is_empty());
    }
}
