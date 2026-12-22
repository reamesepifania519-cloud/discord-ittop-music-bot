mod import;
mod library;
mod player;
mod speech;
mod storage;
use anyhow::{Context as _, Result, ensure};
use library::validate_audio;
use player::{Player, Server};
use serenity::{all::*, async_trait};
use songbird::SerenityInit;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use storage::{S3, Storage};
use tokio::sync::{Mutex, OnceCell};

fn commands() -> Vec<CreateCommand> {
    use CommandOptionType::{Attachment, Integer, String};
    let cmd = |name, desc| {
        CreateCommand::new(name)
            .description(desc)
            .contexts(vec![InteractionContext::Guild])
    };
    let opt = |kind, name, desc| CreateCommandOption::new(kind, name, desc).required(true);
    let track = || opt(String, "track", "Название трека").max_length(60);
    let list = || opt(String, "list", "Название плейлиста").max_length(60);
    let page = || {
        opt(Integer, "page", "Номер страницы")
            .required(false)
            .min_int_value(1)
            .max_int_value(1000000)
    };
    vec![
        cmd("upload", "Сохранить MP3 или WAV")
            .add_option(track())
            .add_option(opt(Attachment, "file", "Аудиофайл до 25 МиБ").required(false))
            .add_option(
                opt(
                    String,
                    "url",
                    "Прямая HTTPS-ссылка на MP3 или WAV в S3 до 25 МиБ",
                )
                .required(false),
            ),
        cmd("tracks", "Библиотека сервера").add_option(page()),
        cmd("play", "Включить трек или добавить в очередь").add_option(track()),
        cmd("playlist_add", "Добавить трек в плейлист или создать новый")
            .add_option(list())
            .add_option(track()),
        cmd("playlist_remove", "Удалить позицию из плейлиста")
            .add_option(list())
            .add_option(opt(Integer, "position", "Номер трека в плейлисте").min_int_value(1)),
        cmd("playlists", "Все плейлисты или содержимое одного")
            .add_option(list().required(false))
            .add_option(page()),
        cmd("play_playlist", "Добавить плейлист в очередь").add_option(list()),
        cmd("queue", "Текущий трек и очередь").add_option(page()),
        cmd("panel", "Показать плеер с кнопками здесь"),
        cmd("pause", "Поставить на паузу"),
        cmd("resume", "Продолжить"),
        cmd("skip", "Пропустить трек"),
        cmd("stop", "Очистить очередь и выйти"),
        cmd("loop", "Выбрать режим повтора").add_option(
            opt(String, "mode", "Повтор")
                .add_string_choice("Выключен", "off")
                .add_string_choice("Трек", "one")
                .add_string_choice("Очередь", "all"),
        ),
    ]
}

#[derive(Default)]
struct Bot {
    servers: Mutex<HashMap<GuildId, Arc<OnceCell<Arc<Server>>>>>,
    s3: Option<Arc<S3>>,
    data_dir: PathBuf,
}

impl Bot {
    async fn server(&self, ctx: &Context, id: GuildId) -> Result<Arc<Server>> {
        let cell = self.servers.lock().await.entry(id).or_default().clone();
        cell.get_or_try_init(|| async {
            let storage = Storage {
                dir: self.data_dir.join(id.to_string()),
                s3: self.s3.clone(),
            };
            let library = storage
                .load()
                .await
                .context("Не удалось открыть библиотеку")?;
            Ok(Arc::new(Server {
                id,
                storage,
                voice: songbird::get(ctx).await.unwrap(),
                http: ctx.http.clone(),
                state: Mutex::new(Player::new(library)),
            }))
        })
        .await
        .cloned()
    }
}

async fn voice_channel(ctx: &Context, s: &Server, user: UserId) -> Result<ChannelId> {
    let ch =
        s.id.to_guild_cached(&ctx.cache)
            .and_then(|g| g.voice_states.get(&user)?.channel_id)
            .context("Сначала войдите в голосовой канал")?;
    if let Some(call) = s.voice.get(s.id)
        && let Some(current) = call.lock().await.current_channel()
    {
        ensure!(
            current.0.get() == ch.get(),
            "Войдите в голосовой канал бота"
        );
    }
    Ok(ch)
}

fn page<'a>(items: impl Iterator<Item = &'a String>, number: usize) -> String {
    let lines = items
        .enumerate()
        .skip((number - 1) * 10)
        .take(10)
        .map(|(i, name)| format!("{}. {}", i + 1, name))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        "На этой странице пока пусто".into()
    } else {
        lines.join("\n")
    }
}

async fn command(ctx: &Context, s: &Arc<Server>, c: &CommandInteraction) -> Result<String> {
    let option = |key: &str| {
        c.data
            .options
            .iter()
            .find(|o| o.name == key)
            .map(|o| &o.value)
    };
    let arg = |key: &str| -> Result<&str> {
        let value = option(key).and_then(|v| v.as_str()).unwrap_or("").trim();
        ensure!(
            !value.is_empty() && !value.chars().any(char::is_control),
            "Введите название без переносов строк"
        );
        Ok(value)
    };
    let number = option("page").and_then(|v| v.as_i64()).unwrap_or(1) as usize;
    let name = c.data.name.as_str();
    if matches!(name, "upload" | "playlist_add" | "playlist_remove") {
        s.storage.check_persistence()?;
    }
    if name == "upload" {
        let title = arg("track")?;
        let _permit = import::permit()?;
        ensure!(
            !s.state.lock().await.library.tracks.contains_key(title),
            "Название уже занято"
        );
        let (data, ext) = match (c.data.resolved.attachments.values().next(), option("url")) {
            (Some(file), None) => {
                ensure!(file.size <= 25 * 1024 * 1024, "Максимум 25 МиБ");
                let ext = import::extension(&file.filename)?;
                (
                    file.download()
                        .await
                        .context("Не удалось скачать вложение")?,
                    ext,
                )
            }
            (None, Some(_)) => import::download(arg("url")?).await?,
            _ => anyhow::bail!("Укажите только один источник: файл или ссылку S3"),
        };
        let filename = format!("{}.{}", c.id, ext);
        let data = tokio::task::spawn_blocking(move || validate_audio(data, &ext))
            .await?
            .context("Аудиофайл повреждён или формат не поддерживается")?;
        let mut p = s.state.lock().await;
        ensure!(!p.library.tracks.contains_key(title), "Название уже занято");
        let mut lib = p.library.clone();
        lib.tracks.insert(title.to_owned(), filename.clone());
        s.storage.upload(&lib, &filename, data).await?;
        p.library = lib;
        return Ok(format!("Сохранено 🎵 {title}"));
    }
    let mut p = s.state.lock().await;
    match name {
        "tracks" => return Ok(page(p.library.tracks.keys(), number)),
        "queue" => return Ok(page(p.queue.items.iter(), number)),
        "playlists" => {
            return Ok(if option("list").is_some() {
                page(
                    p.library
                        .lists
                        .get(arg("list")?)
                        .context("Плейлист не найден")?
                        .iter(),
                    number,
                )
            } else {
                page(p.library.lists.keys(), number)
            });
        }
        "playlist_add" | "playlist_remove" => {
            let mut lib = p.library.clone();
            let list = arg("list")?;
            if name == "playlist_add" {
                lib.append(list, arg("track")?)?
            } else {
                let pos = option("position")
                    .and_then(|v| v.as_i64())
                    .context("Нужен номер")? as usize;
                let items = lib.lists.get_mut(list).context("Плейлист не найден")?;
                ensure!((1..=items.len()).contains(&pos), "Нет такой позиции");
                items.remove(pos - 1);
                if items.is_empty() {
                    lib.lists.remove(list);
                }
            }
            s.storage
                .save(&lib)
                .await
                .context("Ошибка сохранения плейлиста")?;
            p.library = lib;
            return Ok("Плейлисты обновлены".into());
        }
        _ => {}
    }
    let channel = voice_channel(ctx, s, c.user.id).await?;
    match name {
        "play" | "play_playlist" => {
            let tracks = if name == "play" {
                let title = arg("track")?;
                p.library.file(title)?;
                vec![title.to_owned()]
            } else {
                p.library
                    .lists
                    .get(arg("list")?)
                    .context("Плейлист не найден")?
                    .clone()
            };
            let count = tracks.len();
            ensure!(
                p.queue.items.len() + count <= 500,
                "В очереди может быть до 500 треков"
            );
            let first = !p.active();
            if first {
                let call = s.voice.get_or_insert(s.id);
                if speech::provider().is_some() {
                    speech::listen(ctx, s, &call).await;
                }
                if let Err(e) = s.voice.join(s.id, channel).await {
                    let _ = s.voice.remove(s.id).await;
                    return Err(e)
                        .context("Не удалось войти в голосовой канал. Проверьте права бота");
                }
            }
            p.queue.items.extend(tracks);
            if first {
                p.start(s).await?;
                p.show(s,c.channel_id).await.context("Музыка запущена, но не удалось отправить панель. Проверьте права и вызовите /panel")?
            } else {
                p.refresh(s).await;
            }
            return Ok(format!("Добавлено в очередь: {count}"));
        }
        "panel" => {
            p.show(s, c.channel_id)
                .await
                .context("Не удалось отправить панель")?;
        }
        _ => {
            p.control(s, if name == "loop" { arg("mode")? } else { name })
                .await?;
            p.refresh(s).await;
        }
    }
    Ok("Готово".into())
}

fn response(result: Result<String>) -> EditInteractionResponse {
    let text = result.unwrap_or_else(|e| {
        eprintln!("{e:#}");
        format!("⚠ {e}")
    });
    EditInteractionResponse::new()
        .content(text)
        .allowed_mentions(CreateAllowedMentions::new())
}

#[async_trait]
impl EventHandler for Bot {
    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(c) => {
                let Some(id) = c.guild_id else { return };
                if c.defer_ephemeral(&ctx.http).await.is_err() {
                    return;
                }
                let result = async {
                    let s = self.server(&ctx, id).await?;
                    command(&ctx, &s, &c).await
                }
                .await;
                let _ = c.edit_response(&ctx.http, response(result)).await;
            }
            Interaction::Component(b) => {
                let Some(id) = b.guild_id else { return };
                if b.defer_ephemeral(&ctx.http).await.is_err() {
                    return;
                }
                let result = async {
                    let s = self.server(&ctx, id).await?;
                    let mut p = s.state.lock().await;
                    ensure!(p.is_panel(b.message.id), "Панель устарела. Вызовите /panel");
                    voice_channel(&ctx, &s, b.user.id).await?;
                    p.control(&s, &b.data.custom_id).await?;
                    p.refresh(&s).await;
                    Ok("Готово".into())
                }
                .await;
                let _ = b.edit_response(&ctx.http, response(result)).await;
            }
            _ => {}
        }
    }
    async fn ready(&self, _: Context, r: Ready) {
        println!("{} подключён", r.user.name)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_target(true)
        .with_ansi(false)
        .try_init();
    let token = std::env::var("DISCORD_TOKEN").context("Задайте DISCORD_TOKEN")?;
    let s3 = S3::from_env()?;
    let data_dir = storage::railway_volume().unwrap_or_else(|| PathBuf::from("data"));
    if s3.is_some() {
        println!("Хранилище музыки и плейлистов: S3");
    } else if storage::temporary_disk() {
        eprintln!("Нет S3 или Railway Volume. Загрузка песен и изменение плейлистов отключены");
    } else {
        println!("Хранилище музыки и плейлистов: {}", data_dir.display());
    }
    let mut client = Client::builder(
        token,
        GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES,
    )
    .event_handler(Bot {
        s3,
        data_dir,
        ..Default::default()
    })
    .register_songbird_from_config(speech::config())
    .await?;
    let app = client.http.get_current_application_info().await?;
    client.http.set_application_id(app.id);
    Command::set_global_commands(&client.http, commands()).await?;
    client.start().await?;
    Ok(())
}
