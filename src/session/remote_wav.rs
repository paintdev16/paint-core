use std::io::Cursor;
use std::net::IpAddr;
use std::time::Duration;

use reqwest::{StatusCode, Url};
use rodio::buffer::SamplesBuffer;
use rodio::{Decoder, Source};

use super::collect_samples;

const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
pub enum RemoteWavError {
    #[error("indica una URL HTTPS sin usuario ni contraseña, o una URL HTTP de loopback")]
    InvalidUrl,
    #[error("no se pudo descargar el WAV")]
    Network(#[source] reqwest::Error),
    #[error("el servidor de audio respondió con HTTP {0}")]
    HttpStatus(u16),
    #[error("la descarga de audio supera 32 MiB")]
    DownloadTooLarge,
    #[error("la respuesta no contiene un WAV con muestras de audio")]
    InvalidWav,
    #[error("el WAV remoto requiere audio mono o estéreo y una frecuencia entre 8 y 192 kHz")]
    UnsupportedFormat,
    #[error("el audio decodificado supera 64 MiB")]
    AudioTooLarge,
    #[error("falló la tarea de decodificación del WAV")]
    DecodeTask(#[source] tokio::task::JoinError),
}

/// A WAV fetched and decoded before it is added to a playback session.
pub struct RemoteWav {
    pub(super) samples: SamplesBuffer,
}

impl RemoteWav {
    /// Downloads a direct WAV URL that the caller is authorized to access.
    ///
    /// HTTPS and HTTP on literal loopback addresses are accepted. The request uses
    /// no cookies or redirects. Pass URLs selected or validated by the caller.
    pub async fn fetch(url: &str) -> Result<Self, RemoteWavError> {
        let url = validated_url(url)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(DOWNLOAD_TIMEOUT)
            .build()
            .map_err(network_error)?;
        let response = client.get(url).send().await.map_err(network_error)?;
        if response.status() != StatusCode::OK {
            return Err(RemoteWavError::HttpStatus(response.status().as_u16()));
        }
        Self::from_bytes(read_audio_body(response, MAX_DOWNLOAD_BYTES).await?).await
    }

    /// Decodes WAV bytes obtained through an authorized transport supplied by the caller.
    pub async fn from_bytes(bytes: Vec<u8>) -> Result<Self, RemoteWavError> {
        if bytes.len() > MAX_DOWNLOAD_BYTES {
            return Err(RemoteWavError::DownloadTooLarge);
        }
        let samples = tokio::task::spawn_blocking(move || decode_wav(bytes))
            .await
            .map_err(RemoteWavError::DecodeTask)??;
        Ok(Self { samples })
    }
}

fn validated_url(input: &str) -> Result<Url, RemoteWavError> {
    let url = Url::parse(input).map_err(|_| RemoteWavError::InvalidUrl)?;
    let host = url.host_str().ok_or(RemoteWavError::InvalidUrl)?;
    let loopback = host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
    {
        return Err(RemoteWavError::InvalidUrl);
    }
    Ok(url)
}

async fn read_audio_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, RemoteWavError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(RemoteWavError::DownloadTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if chunk.len() > max_bytes - bytes.len() {
            return Err(RemoteWavError::DownloadTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode_wav(bytes: Vec<u8>) -> Result<SamplesBuffer, RemoteWavError> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(RemoteWavError::InvalidWav);
    }
    let decoder = Decoder::try_from(Cursor::new(bytes)).map_err(|_| RemoteWavError::InvalidWav)?;
    if decoder.channels().get() > 2 || !(8_000..=192_000).contains(&decoder.sample_rate().get()) {
        return Err(RemoteWavError::UnsupportedFormat);
    }
    let samples = collect_samples(decoder).ok_or(RemoteWavError::AudioTooLarge)?;
    if samples
        .total_duration()
        .is_some_and(|duration| duration.is_zero())
    {
        return Err(RemoteWavError::InvalidWav);
    }
    Ok(samples)
}

fn network_error(error: reqwest::Error) -> RemoteWavError {
    RemoteWavError::Network(error.without_url())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn remote_wav_checks_format_and_output_sample_rate() {
        let mut wav = include_bytes!("../../tests/fixtures/tone.wav").to_vec();
        let sample_rate = 7_999_u32;
        wav[24..28].copy_from_slice(&sample_rate.to_le_bytes());
        wav[28..32].copy_from_slice(&(sample_rate * 2).to_le_bytes());
        assert!(matches!(
            decode_wav(wav),
            Err(RemoteWavError::UnsupportedFormat)
        ));

        use super::super::compatible_sample_rates;
        assert!(compatible_sample_rates(44_100, 48_000));
        assert!(!compatible_sample_rates(191_999, 48_000));
    }

    #[tokio::test]
    async fn rejects_oversized_remote_wav_with_or_without_content_length() {
        let server = MockServer::start().await;
        for chunked in [false, true] {
            let mut template = ResponseTemplate::new(200).set_body_bytes(vec![0; 9]);
            if chunked {
                template = template.insert_header("transfer-encoding", "chunked");
            }
            let mock = Mock::given(wiremock::matchers::method("GET"))
                .respond_with(template)
                .mount_as_scoped(&server)
                .await;
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(server.uri())
                .send()
                .await
                .unwrap();
            assert_eq!(response.content_length(), (!chunked).then_some(9));
            assert!(matches!(
                read_audio_body(response, 8).await,
                Err(RemoteWavError::DownloadTooLarge)
            ));
            drop(mock);
        }
    }
}
