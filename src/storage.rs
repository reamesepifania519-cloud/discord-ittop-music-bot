use crate::library::Library;
use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, Url, redirect::Policy};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use songbird::input::{File, HttpRequest, Input};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::fs;

pub struct S3 {
    client: Client,
    bucket: Bucket,
    credentials: Credentials,
}

fn bucket_for(mut url: Url, name: String, region: String) -> Result<Bucket> {
    ensure!(
        !name.contains('/') && name.trim() == name,
        "S3_BUCKET должен содержать только имя бакета без пути"
    );
    if url.host_str() == Some("s3.actimate.ru") {
        if url.path().trim_matches('/') == name {
            url.set_path("/");
        }
        ensure!(
            url.path() == "/",
            "Укажите S3_ENDPOINT=https://s3.actimate.ru без пути и имени бакета"
        );
    }
    let style = if url.host_str() == Some("t3.storageapi.dev") {
        UrlStyle::VirtualHost
    } else {
        UrlStyle::Path
    };
    Ok(Bucket::new(url, style, name, region)?)
}

fn check_missing_object(body: &str) -> Result<()> {
    ensure!(
        !body.contains("<Code>NoSuchBucket</Code>"),
        "S3 NoSuchBucket: бакет не найден. Проверьте S3_BUCKET и S3_ENDPOINT"
    );
    ensure!(
        body.contains("<Code>NoSuchKey</Code>"),
        "S3 HTTP 404: проверьте S3_ENDPOINT и имя существующего бакета S3_BUCKET"
    );
    Ok(())
}

impl S3 {
    pub fn from_env() -> Result<Option<Arc<Self>>> {
        let read = |key| std::env::var(key).unwrap_or_default().trim().to_owned();
        let bucket = read("S3_BUCKET");
        let endpoint = read("S3_ENDPOINT");
        let region = read("S3_REGION");
        let key = read("S3_ACCESS_KEY_ID");
        let secret = read("S3_SECRET_ACCESS_KEY");
        let fields = [&bucket, &endpoint, &region, &key, &secret];
        if fields.iter().all(|v| v.is_empty()) {
            return Ok(None);
        }
        ensure!(
            fields.iter().all(|v| !v.trim().is_empty()),
            "Заполните все переменные хранилища S3 из .env.example"
        );
        let url = Url::parse(&endpoint).context("Некорректный S3_ENDPOINT")?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Укажите HTTPS-адрес S3 без ключей и параметров"
        );
        println!(
            "S3 endpoint: {}, bucket: {bucket:?}",
            url.origin().ascii_serialization()
        );
        Ok(Some(Arc::new(Self {
            client: Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(30))
                .build()?,
            bucket: bucket_for(url, bucket, region)?,
            credentials: Credentials::new(key, secret),
        })))
    }

    fn get(&self, key: &str) -> Url {
        self.bucket
            .get_object(Some(&self.credentials), key)
            .sign(Duration::from_secs(3600))
    }

    async fn put(&self, key: &str, data: Vec<u8>) -> Result<()> {
        let url = self
            .bucket
            .put_object(Some(&self.credentials), key)
            .sign(Duration::from_secs(300));
        let response = self
            .client
            .put(url)
            .timeout(Duration::from_secs(90))
            .body(data)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if response.status() == StatusCode::NOT_FOUND {
            anyhow::bail!("S3 PUT 404: проверьте S3_ENDPOINT и имя существующего бакета S3_BUCKET");
        }
        ensure!(
            response.status().is_success(),
            "S3 PUT: {}",
            response.status()
        );
        Ok(())
    }
}

pub fn railway_volume() -> Option<PathBuf> {
    std::env::var_os("RAILWAY_VOLUME_MOUNT_PATH")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub fn temporary_disk() -> bool {
    std::env::var_os("RAILWAY_SERVICE_ID").is_some() && railway_volume().is_none()
}

pub struct Storage {
    pub dir: PathBuf,
    pub s3: Option<Arc<S3>>,
}

impl Storage {
    pub fn check_persistence(&self) -> Result<()> {
        ensure!(
            self.s3.is_some() || !temporary_disk(),
            "У Railway временный диск. Подключите S3 или Railway Volume к /app/data для сохранения песен и плейлистов"
        );
        Ok(())
    }

    fn key(&self, file: &str) -> String {
        format!(
            "music/{}/{}",
            self.dir.file_name().unwrap().to_string_lossy(),
            file
        )
    }

    pub async fn load(&self) -> Result<Library> {
        let Some(s3) = &self.s3 else {
            return Library::load(&self.dir).await;
        };
        let response = s3
            .client
            .get(s3.get(&self.key("library.json")))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if response.status() == StatusCode::NOT_FOUND {
            let body = response.text().await.map_err(reqwest::Error::without_url)?;
            check_missing_object(&body)?;
            if !fs::try_exists(self.dir.join("library.json")).await? {
                return Ok(Library::default());
            }
            let library = Library::load(&self.dir).await?;
            // Publish the index last so a failed copy can be retried.
            for title in library.tracks.keys() {
                let file = library.file(title)?;
                s3.put(&self.key(file), fs::read(self.dir.join(file)).await?)
                    .await?;
            }
            self.save(&library).await?;
            return Ok(library);
        }
        ensure!(
            response.status() == StatusCode::OK,
            "S3 GET: {}",
            response.status()
        );
        let data = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)?;
        let library: Library = serde_json::from_slice(&data)?;
        for title in library.tracks.keys() {
            library.file(title)?;
        }
        Ok(library)
    }

    pub async fn save(&self, library: &Library) -> Result<()> {
        if let Some(s3) = &self.s3 {
            s3.put(&self.key("library.json"), serde_json::to_vec(library)?)
                .await
        } else {
            library.save(&self.dir).await
        }
    }

    pub async fn upload(&self, library: &Library, file: &str, data: Vec<u8>) -> Result<()> {
        if let Some(s3) = &self.s3 {
            s3.put(&self.key(file), data)
                .await
                .context("Ошибка записи аудио в S3")?;
            // A timeout can occur after S3 committed the index. Keep the audio in that case.
            return self
                .save(library)
                .await
                .context("Ошибка сохранения библиотеки в S3");
        }
        let path = self.dir.join(file);
        fs::write(&path, data)
            .await
            .context("Ошибка записи аудио")?;
        if let Err(e) = self.save(library).await {
            let _ = fs::remove_file(path).await;
            return Err(e.context("Ошибка сохранения библиотеки"));
        }
        Ok(())
    }

    pub fn input(&self, file: &str) -> Input {
        match &self.s3 {
            Some(s3) => HttpRequest::new(s3.client.clone(), s3.get(&self.key(file)).into()).into(),
            None => File::new(self.dir.join(file)).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[test]
    fn only_missing_catalog_allows_initialization() -> Result<()> {
        check_missing_object("<Error><Code>NoSuchKey</Code></Error>")?;
        assert!(check_missing_object("<Error><Code>NoSuchBucket</Code></Error>").is_err());
        assert!(check_missing_object("404 page not found").is_err());
        for endpoint in ["https://s3.actimate.ru", "https://s3.actimate.ru/songs/"] {
            let bucket = bucket_for(Url::parse(endpoint)?, "songs".into(), "us-east-1".into())?;
            let url = bucket
                .get_object(None, "music/42/library.json")
                .sign(Duration::from_secs(60));
            assert_eq!(url.path(), "/songs/music/42/library.json");
        }
        Ok(())
    }

    #[test]
    fn railway_bucket_uses_virtual_host() -> Result<()> {
        let bucket = bucket_for(
            Url::parse("https://t3.storageapi.dev")?,
            "music-123".into(),
            "auto".into(),
        )?;
        let url = bucket
            .get_object(None, "music/42/library.json")
            .sign(Duration::from_secs(60));
        assert_eq!(url.host_str(), Some("music-123.t3.storageapi.dev"));
        assert_eq!(url.path(), "/music/42/library.json");
        Ok(())
    }

    #[tokio::test]
    async fn migrate_upload_reload_and_stream() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        let dir = std::env::temp_dir()
            .join(format!("music-s3-{}", std::process::id()))
            .join("42");
        let storage = Storage {
            dir: dir.clone(),
            s3: Some(Arc::new(S3 {
                client: Client::builder().no_proxy().build()?,
                bucket: bucket_for(url, "songs".into(), "us-east-1".into())?,
                credentials: Credentials::new("test", "secret"),
            })),
        };
        let mock = tokio::spawn(async move {
            let mut catalog = Vec::new();
            for (method, file, status) in [
                ("GET", "library.json", "404 Not Found"),
                ("PUT", "1.wav", "200 OK"),
                ("PUT", "library.json", "200 OK"),
                ("PUT", "2.mp3", "200 OK"),
                ("PUT", "library.json", "200 OK"),
                ("PUT", "library.json", "200 OK"),
                ("GET", "library.json", "200 OK"),
                ("GET", "2.mp3", "200 OK"),
                ("GET", "library.json", "403 Forbidden"),
            ] {
                let (stream, _) = listener.accept().await?;
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                assert!(line.starts_with(&format!("{method} /songs/music/42/{file}?")));
                assert!(line.contains("X-Amz-Signature="));
                let mut size = 0;
                loop {
                    line.clear();
                    ensure!(stream.read_line(&mut line).await? > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(len) = line.to_lowercase().strip_prefix("content-length: ") {
                        size = len.trim().parse()?;
                    }
                }
                let mut data = vec![0; size];
                stream.read_exact(&mut data).await?;
                if method == "PUT" {
                    match file {
                        "library.json" => catalog = data,
                        "1.wav" => assert_eq!(data, b"old"),
                        _ => assert_eq!(data, b"new"),
                    }
                }
                let body: &[u8] = match (method, file) {
                    ("GET", "library.json") if status.starts_with("404") => {
                        b"<Error><Code>NoSuchKey</Code></Error>"
                    }
                    ("GET", "library.json") => &catalog,
                    ("GET", _) => b"new",
                    _ => b"",
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await?;
                stream.write_all(body).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let mut old = Library::load(&dir).await?;
        old.tracks.insert("a".into(), "1.wav".into());
        old.append("mix", "a")?;
        fs::write(dir.join("1.wav"), b"old").await?;
        old.save(&dir).await?;
        let mut library = storage.load().await?;
        assert_eq!(fs::read(dir.join("1.wav")).await?, b"old");
        fs::remove_dir_all(dir.parent().unwrap()).await?;
        library.tracks.insert("b".into(), "2.mp3".into());
        storage.upload(&library, "2.mp3", b"new".to_vec()).await?;
        library.append("mix", "b")?;
        storage.save(&library).await?;
        drop(library);
        let storage = Storage {
            dir: dir.clone(),
            s3: storage.s3,
        };
        let restored = storage.load().await?;
        assert_eq!(restored.lists["mix"], ["a", "b"]);
        assert_eq!(restored.file("a")?, "1.wav");
        assert_eq!(restored.file("b")?, "2.mp3");
        storage.input(restored.file("b")?).make_live_async().await?;
        assert!(storage.load().await.is_err());
        assert!(!dir.exists());
        mock.await??;
        Ok(())
    }
}
