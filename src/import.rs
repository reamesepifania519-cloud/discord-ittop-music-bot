use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url, redirect::Policy};
use std::time::Duration;
use tokio::sync::Semaphore;

const LIMIT: usize = 25 * 1024 * 1024;
static UPLOADS: Semaphore = Semaphore::const_new(2);

pub fn extension(path: &str) -> Result<String> {
    let ext = path
        .rsplit_once('.')
        .context("Нужен MP3 или WAV")?
        .1
        .to_ascii_lowercase();
    ensure!(matches!(ext.as_str(), "mp3" | "wav"), "Нужен MP3 или WAV");
    Ok(ext)
}

fn allowed(host: &str, extra: &str) -> bool {
    if host == "s3.actimate.ru"
        || host == "storage.yandexcloud.net"
        || host.ends_with(".storage.yandexcloud.net")
        || extra
            .split(',')
            .any(|h| h.trim().eq_ignore_ascii_case(host))
    {
        return true;
    }
    host.strip_suffix(".amazonaws.com").is_some_and(|prefix| {
        let mut labels = prefix.rsplit('.');
        let last = labels.next();
        last == Some("s3") || labels.next() == Some("s3")
    })
}

fn parse(link: &str, extra: &str) -> Result<(Url, String)> {
    let url = Url::parse(link).context("Некорректная ссылка")?;
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.domain().is_some_and(|host| allowed(host, extra)),
        "Нужна прямая HTTPS-ссылка с разрешённого S3-сервера"
    );
    let ext = extension(url.path())?;
    Ok((url, ext))
}

pub fn permit() -> Result<tokio::sync::SemaphorePermit<'static>> {
    UPLOADS
        .try_acquire()
        .context("Уже идут две загрузки. Попробуйте чуть позже")
}

pub async fn download(link: &str) -> Result<(Vec<u8>, String)> {
    let (url, ext) = parse(link, &std::env::var("S3_ALLOWED_HOSTS").unwrap_or_default())?;
    // A redirect could bypass the host allowlist. Never log signed query strings.
    let mut res = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(90))
        .build()?
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Не удалось подключиться к S3")?;
    ensure!(
        res.status() == reqwest::StatusCode::OK,
        "S3 вернул HTTP {}. Проверьте доступ и срок действия ссылки",
        res.status().as_u16()
    );
    ensure!(
        res.content_length().unwrap_or_default() <= LIMIT as u64,
        "Максимум 25 МиБ"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Загрузка из S3 прервана")?
    {
        ensure!(bytes.len() + chunk.len() <= LIMIT, "Максимум 25 МиБ");
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, ext))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_url() {
        let link = "https://s3.actimate.ru/public/My%20Song.MP3?X-Amz-Signature=a%2Bb%3D&x=3";
        let (url, ext) = parse(link, "").unwrap();
        assert_eq!(url.as_str(), link);
        assert_eq!(ext, "mp3");
        assert!(parse("https://music.s3.eu-west-1.amazonaws.com/a.wav", "").is_ok());
        assert!(parse("https://storage.example/a.wav", "storage.example").is_ok());
    }
    #[test]
    fn rejects_other_targets() {
        for link in [
            "http://s3.actimate.ru/public/a.wav",
            "https://s3.actimate.ru.evil.org/a.mp3",
            "https://s3.actimate.ru@localhost/a.mp3",
            "https://127.0.0.1/a.wav",
            "https://s3.actimate.ru:8080/a.mp3",
            "https://s3.actimate.ru/public/a.txt?x=.mp3",
        ] {
            assert!(parse(link, "").is_err());
        }
    }
}
