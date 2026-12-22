use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Cursor, path::Path};
use symphonia::core::{
    codecs::{CODEC_TYPE_MP3, DecoderOptions},
    io::MediaSourceStream,
    probe::Hint,
};
use tokio::fs;

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Library {
    pub tracks: BTreeMap<String, String>,
    pub lists: BTreeMap<String, Vec<String>>,
}

pub fn validate_audio(bytes: Vec<u8>, ext: &str) -> Result<Vec<u8>> {
    let wave = bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE");
    ensure!(
        wave == (ext == "wav"),
        "Формат файла не соответствует расширению"
    );
    let src = MediaSourceStream::new(Box::new(Cursor::new(bytes.clone())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(ext);
    let mut fmt = symphonia::default::get_probe()
        .format(&hint, src, &Default::default(), &Default::default())?
        .format;
    let track = fmt.default_track().context("Нет аудио")?;
    ensure!(
        wave || track.codec_params.codec == CODEC_TYPE_MP3,
        "Ожидался MP3"
    );
    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    for _ in 0..16 {
        if decoder
            .decode(&fmt.next_packet()?)
            .is_ok_and(|audio| audio.frames() > 0)
        {
            return Ok(bytes);
        }
    }
    anyhow::bail!("Нет звука")
}

impl Library {
    pub async fn load(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).await?;
        match fs::read(dir.join("library.json")).await {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub async fn save(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("library.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?).await?;
        fs::rename(tmp, dir.join("library.json")).await?;
        Ok(())
    }
    pub fn file(&self, title: &str) -> Result<&str> {
        let file = self
            .tracks
            .get(title)
            .context("Трек не найден. См. /tracks")?;
        ensure!(
            file.split_once('.').is_some_and(|(id, ext)| !id.is_empty()
                && id.bytes().all(|v| v.is_ascii_digit())
                && matches!(ext, "wav" | "mp3")),
            "Повреждённое имя файла в библиотеке"
        );
        Ok(file)
    }
    pub fn append(&mut self, list: &str, title: &str) -> Result<()> {
        ensure!(
            self.tracks.contains_key(title),
            "Трек не найден. См. /tracks"
        );
        self.lists
            .entry(list.to_owned())
            .or_default()
            .push(title.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn persistence() {
        let dir = std::env::temp_dir().join(format!("ittop-{}", std::process::id()));
        let mut lib = Library::load(&dir).await.unwrap();
        assert!(lib.append("mix", "missing").is_err());
        lib.tracks.insert("a".into(), "123.wav".into());
        lib.append("mix", "a").unwrap();
        lib.save(&dir).await.unwrap();
        let mut restored = Library::load(&dir).await.unwrap();
        assert_eq!(restored.lists["mix"], ["a"]);
        assert_eq!(restored.file("a").unwrap(), "123.wav");
        restored.tracks.insert("a".into(), "../123.wav".into());
        assert!(restored.file("a").is_err());
        fs::remove_dir_all(dir).await.unwrap();
    }
    #[test]
    fn mp3() {
        // MPEG-1 Layer III, 128 kbps, 44.1 kHz, silent frames.
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        assert!(validate_audio(frame.repeat(4), "mp3").is_ok());
    }
    #[test]
    fn audio() {
        let mut wav=b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0".to_vec();
        wav.extend([0; 4]);
        assert!(validate_audio(wav.clone(), "wav").is_ok());
        assert!(validate_audio(wav, "mp3").is_err());
        assert!(validate_audio(vec![0; 128], "mp3").is_err());
    }
}
