use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aitalk_sdk::{
    AiTalkSdk, Engine, EngineLicense, Tts, TtsParameter, VoiceDictionaryMetaContainer,
};
use anyhow::Result;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use hound::{SampleFormat, WavSpec, WavWriter};
use mp3lame_encoder::{Bitrate, Builder, FlushGap, MonoPcm};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    #[arg(long, default_value_t = 3000)]
    port: u16,
    #[arg(long, env = "AIVOICE_DIR")]
    aivoice_dir: PathBuf,
    #[arg(long, env = "AITALK_LICENSE_CODE", hide_env_values = true)]
    license_code: String,
    #[arg(long, env = "AITALK_PRODUCT", hide_env_values = true)]
    product: String,
    #[arg(long, env = "AITALK_SERVER_TOKEN", hide_env_values = true)]
    token: String,
}

struct AppState {
    engine: &'static Engine,
    tts: Mutex<Tts>,
    voices: BTreeMap<String, Voice>,
}

struct Voice {
    sample_rate: u32,
    style_color_labels: Vec<String>,
}

#[derive(Serialize)]
struct VoiceResponse {
    name: String,
    style_color_labels: Vec<String>,
}

#[derive(Deserialize)]
struct AiKanaRequest {
    text: String,
    voice: String,
}

#[derive(Deserialize)]
struct SynthesizeRequest {
    text: String,
    type_of_input: Option<TypeOfInput>,
    voice: String,
    merge: Option<Merge>,
    parameters: Option<Parameters>,
    sample_rate: Option<u32>,
    #[serde(default)]
    format: Format,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TypeOfInput {
    Plain,
    #[serde(rename = "aikana")]
    AiKana,
}

#[derive(Deserialize)]
struct Merge {
    additional_voice: String,
    level: MergeProsodyLevel,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MergeProsodyLevel {
    Level1,
    Level2,
}

#[derive(Deserialize)]
struct Parameters {
    wait_last: Option<bool>,
    wait_time_begin_text: Option<i32>,
    wait_time_end_text: Option<i32>,
    wait_time_middle_text: Option<i32>,
    wait_time_long_text: Option<i32>,
    wait_time_eos: Option<i32>,
    volume: Option<f64>,
    rate: Option<f64>,
    pitch: Option<f64>,
    emphasis: Option<f64>,
    master_volume: Option<f64>,
    style_color: Option<BTreeMap<String, f64>>,
    fixed_pause_settings: Option<FixedPauseSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FixedPauseSettings {
    FlexibleByRate,
    Fixed,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    #[default]
    Wav,
    Mp3,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    let args = Args::parse();
    let editor_dir = args.aivoice_dir.join("AIVoiceEditor");
    let sdk = unsafe { AiTalkSdk::new(editor_dir.join("AITalk_SDK.dll")) }?;
    let engine = Engine::init_once(
        sdk,
        &editor_dir,
        EngineLicense {
            path: editor_dir.join("aitalk5.lic"),
            code: args.license_code,
            values: vec![(3, args.product)],
        },
    )?;

    let state = Arc::new(AppState::new(engine, &args.aivoice_dir)?);
    let app = Router::new()
        .route("/voices", get(get_voices))
        .route("/aikana", post(generate_aikana))
        .route("/synthesize", post(synthesize))
        .route_layer(middleware::from_fn_with_state(args.token.into(), auth))
        .with_state(state);

    let listener = TcpListener::bind((args.host.as_str(), args.port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

impl AppState {
    fn new(engine: &'static Engine, aivoice_dir: &Path) -> Result<Self> {
        let lang_dic = aivoice_dir.join(r"Lang\standard\standard.aildic");
        let voice_dir = aivoice_dir.join("Voice");
        let mut voices = BTreeMap::new();
        let mut tts = Tts::new(engine)?;
        tts.put_language_dictionary("standard", &lang_dic)?;

        for entry in fs::read_dir(&voice_dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = entry.path();
            let voice_dic = path.join(format!("{name}.aivdic"));
            if !voice_dic.is_file() {
                continue;
            }

            let meta = VoiceDictionaryMetaContainer::new(engine, &voice_dic)?;
            let sample_rate = u32::try_from(meta.rate()?)?;
            let style_color_labels = serde_json::from_str(&meta.style_color_labels()?)?;
            tts.put_voice_dictionary_license(&name, &path.join("voice.lic"))?;
            tts.put_voice_dictionary(&name, &voice_dic)?;

            voices.insert(
                name,
                Voice {
                    sample_rate,
                    style_color_labels,
                },
            );
        }
        tts.select_language_dictionary("standard")?;

        Ok(Self {
            engine,
            tts: Mutex::new(tts),
            voices,
        })
    }
}

async fn auth(
    State(token): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    match request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    {
        Some(value) if value.as_bytes().ct_eq(token.as_bytes()).into() => {
            Ok(next.run(request).await)
        }
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn get_voices(State(state): State<Arc<AppState>>) -> Json<Vec<VoiceResponse>> {
    Json(
        state
            .voices
            .iter()
            .map(|(name, voice)| VoiceResponse {
                name: name.clone(),
                style_color_labels: voice.style_color_labels.clone(),
            })
            .collect(),
    )
}

async fn generate_aikana(
    State(state): State<Arc<AppState>>,
    Json(request): Json<AiKanaRequest>,
) -> Result<Json<String>, StatusCode> {
    let aikana = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut tts = state.tts.lock().unwrap().duplicate()?;
        tts.select_voice_dictionary(&request.voice)?;
        Ok(tts.generate_aikana_container(&request.text)?.aikana()?)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(aikana))
}

async fn synthesize(
    State(state): State<Arc<AppState>>,
    Json(request): Json<SynthesizeRequest>,
) -> Result<Response, StatusCode> {
    let audio = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut tts = state.tts.lock().unwrap().duplicate()?;
        let key = match &request.merge {
            Some(merge) => {
                let key = format!(
                    "{}+{}@{:?}",
                    request.voice, merge.additional_voice, merge.level
                );
                tts.generate_merged_voice_dictionary(
                    &key,
                    &request.voice,
                    &merge.additional_voice,
                    match merge.level {
                        MergeProsodyLevel::Level1 => aitalk_sdk::MergeProsodyLevel::Level1,
                        MergeProsodyLevel::Level2 => aitalk_sdk::MergeProsodyLevel::Level2,
                    },
                )?;
                key
            }
            None => request.voice.clone(),
        };
        tts.select_voice_dictionary(&key)?;
        let voice = &state.voices[&request.voice];
        if let Some(type_of_input) = &request.type_of_input {
            tts.set_type_of_input(match type_of_input {
                TypeOfInput::Plain => aitalk_sdk::TypeOfInput::Plain,
                TypeOfInput::AiKana => aitalk_sdk::TypeOfInput::AiKana,
            })?;
        }
        if let Some(parameters) = &request.parameters {
            let parameter = tts_parameter(state.engine, parameters)?;
            tts.put_parameter("custom", &parameter)?;
            tts.select_parameter("custom")?;
        }

        let mut pcm = Vec::new();
        tts.run(&request.text, |chunk| pcm.extend_from_slice(chunk))?;

        let sample_rate = request.sample_rate.unwrap_or(voice.sample_rate);
        let pcm = if sample_rate == voice.sample_rate {
            pcm
        } else {
            resample_pcm(&pcm, voice.sample_rate, sample_rate)?
        };
        match request.format {
            Format::Wav => encode_wav(&pcm, sample_rate),
            Format::Mp3 => encode_mp3(&pcm, sample_rate),
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let content_type = match request.format {
        Format::Wav => "audio/wav",
        Format::Mp3 => "audio/mpeg",
    };
    Ok(([(header::CONTENT_TYPE, content_type)], audio).into_response())
}

fn tts_parameter(
    engine: &'static Engine,
    parameters: &Parameters,
) -> aitalk_sdk::Result<TtsParameter> {
    let mut parameter = TtsParameter::new(engine)?;
    if let Some(wait_last) = parameters.wait_last {
        parameter.set_wait_last(wait_last)?;
    }
    if let Some(begin_text) = parameters.wait_time_begin_text {
        parameter.set_wait_time_begin_text(begin_text)?;
    }
    if let Some(end_text) = parameters.wait_time_end_text {
        parameter.set_wait_time_end_text(end_text)?;
    }
    if let Some(middle_text) = parameters.wait_time_middle_text {
        parameter.set_wait_time_middle_text(middle_text)?;
    }
    if let Some(long_text) = parameters.wait_time_long_text {
        parameter.set_wait_time_long_text(long_text)?;
    }
    if let Some(eos) = parameters.wait_time_eos {
        parameter.set_wait_time_eos(eos)?;
    }
    if let Some(volume) = parameters.volume {
        parameter.set_volume(volume)?;
    }
    if let Some(rate) = parameters.rate {
        parameter.set_rate(rate)?;
    }
    if let Some(pitch) = parameters.pitch {
        parameter.set_pitch(pitch)?;
    }
    if let Some(emphasis) = parameters.emphasis {
        parameter.set_emphasis(emphasis)?;
    }
    if let Some(master_volume) = parameters.master_volume {
        parameter.set_master_volume(master_volume)?;
    }
    if let Some(style_color) = &parameters.style_color {
        parameter.set_style_color(&format_style_color(style_color))?;
    }
    if let Some(fixed_pause_settings) = &parameters.fixed_pause_settings {
        parameter.set_fixed_pause_settings(match fixed_pause_settings {
            FixedPauseSettings::FlexibleByRate => aitalk_sdk::FixedPauseSettings::FlexibleByRate,
            FixedPauseSettings::Fixed => aitalk_sdk::FixedPauseSettings::Fixed,
        })?;
    }
    Ok(parameter)
}

fn format_style_color(style_color: &BTreeMap<String, f64>) -> String {
    style_color
        .iter()
        .map(|(name, value)| format!("{name}:{value:.2}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn resample_pcm(pcm: &[i16], from: u32, to: u32) -> Result<Vec<i16>> {
    let input: Vec<f64> = pcm
        .iter()
        .map(|&sample| f64::from(sample) / 32768.0)
        .collect();
    let mut resampler = Fft::<f64>::new(from as usize, to as usize, 1024, 1, FixedSync::Both)?;
    let adapter = InterleavedSlice::new(input.as_slice(), 1, input.len())?;
    let output = resampler.process_all(&adapter, input.len(), None)?;
    Ok(output
        .take_data()
        .into_iter()
        .map(|sample| (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect())
}

fn encode_wav(pcm: &[i16], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut buffer = Cursor::new(Vec::new());
    let mut writer = WavWriter::new(&mut buffer, spec)?;
    for &sample in pcm {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(buffer.into_inner())
}

fn encode_mp3(pcm: &[i16], sample_rate: u32) -> Result<Vec<u8>> {
    let mut encoder = Builder::new()
        .unwrap()
        .with_num_channels(1)?
        .with_sample_rate(sample_rate)?
        .with_output_sample_rate(NonZeroU32::new(sample_rate))?
        .with_brate(Bitrate::Kbps128)?
        .with_to_write_vbr_tag(false)?
        .build()?;
    let mut buffer = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(pcm.len()));
    encoder.encode_to_vec(MonoPcm(pcm), &mut buffer)?;
    encoder.flush_to_vec::<FlushGap>(&mut buffer)?;
    Ok(buffer)
}
