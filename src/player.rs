use crate::library::Library;
use anyhow::{Context as _, Result, ensure};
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
            let _ = server.voice.remove(server.id).await;
            return Ok(());
        };
        let file = self.library.file(title)?;
        let call = server.voice.get(server.id).context("Бот отключён")?;
        let mut track = Track::new(server.storage.input(file));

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
                        "Повтор · {mode} · Распознавание речи через {provider} · «{}, пауза»",
                        *crate::speech::NAME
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
