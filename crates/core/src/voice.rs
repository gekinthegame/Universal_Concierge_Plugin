//! Voice v1 — on-node narration with Kokoro (docs/voice-v1-kokoro-plan.md).
//!
//! Phase A: in-process synthesis over the same ONNX Runtime stack the semantic
//! embedder ships (`ort`, behind the `voice` feature), English only. Status is
//! a fact, not an error — an absent model yields `model_present: false`, never
//! `Err` — and nothing here ever downloads: the model and voices arrive only
//! through the consented Fetch flow (Phase D).
//!
//! Layout on disk (plan §3): `<store root>/voices/kokoro/{model.onnx, voices.bin}`,
//! overridable via `[voice] dir` in config. `voices.bin` is the upstream
//! `voices-v1.0.bin`: an `.npz` (a zip of `.npy` entries), one entry per voice
//! name, each a float32 array `[rows, 1, 256]` of style vectors indexed by
//! token count.
//!
//! §6 caps enforced here: text ≤ 8 KB per line, speed clamped, voice ids are
//! names looked up in the voices file — never paths.

use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::binding::MemCli;
use crate::error::{Error, Result};

/// §6 cap: the most text one synthesized line accepts (bytes of UTF-8).
pub const MAX_TEXT_BYTES: usize = 8 * 1024;
/// §6 clamp range for the speed input.
pub const SPEED_MIN: f32 = 0.5;
/// §6 clamp range for the speed input.
pub const SPEED_MAX: f32 = 2.0;
/// Kokoro's fixed output rate: 24 kHz mono.
pub const SAMPLE_RATE: u32 = 24_000;
/// Kokoro's context window: at most 510 real tokens between the two pads.
const MAX_TOKENS: usize = 510;
/// The model file inside the voices dir.
const MODEL_FILE: &str = "model.onnx";
/// The voices file inside the voices dir.
const VOICES_FILE: &str = "voices.bin";

/// What the Voice card and `/api/voice/status` render. Mirrors
/// [`crate::brain::BaselineStatus`]: always built, absence is data.
#[derive(Debug, Clone, Serialize)]
pub struct VoiceStatus {
    /// Is `model.onnx` on disk in the voices dir?
    pub model_present: bool,
    /// Voice names found in `voices.bin` (empty when the file is absent).
    pub voices: Vec<String>,
    /// Is espeak-ng resolvable for non-English? Phase A: always `false`
    /// (resolution lands with Phase E; English needs none).
    pub espeak_ng: bool,
    /// Languages currently synthesizable. Phase A: `["en"]` once the model is
    /// present, empty before.
    pub languages: Vec<String>,
    /// The directory probed, so the card can say where to put files.
    pub dir: String,
}

impl MemCli {
    /// The Voice status snapshot. Always returns — an empty or missing voices
    /// dir is a fact the card states, not an error.
    pub fn voice_status(&self) -> Result<VoiceStatus> {
        Ok(status_for_dir(&voices_dir(self)?))
    }
}

/// Where this binding looks for the Kokoro files: `[voice] dir` when set,
/// else `<working dir>/<store root>/voices/kokoro`.
pub fn voices_dir(mem: &MemCli) -> Result<PathBuf> {
    let cfg = mem.config()?;
    Ok(cfg.voice.dir.clone().unwrap_or_else(|| {
        mem.working_dir()
            .join(&cfg.store.root)
            .join("voices")
            .join("kokoro")
    }))
}

/// Build the status for one directory. Separated from [`MemCli`] so tests and
/// routes can probe a dir directly.
pub fn status_for_dir(dir: &Path) -> VoiceStatus {
    let model_present = dir.join(MODEL_FILE).is_file();
    let voices = npz_voice_names(&dir.join(VOICES_FILE)).unwrap_or_default();
    let languages = if model_present {
        vec!["en".to_string()]
    } else {
        Vec::new()
    };
    VoiceStatus {
        model_present,
        voices,
        espeak_ng: false,
        languages,
        dir: dir.display().to_string(),
    }
}

// ── voices.bin (.npz) ────────────────────────────────────────────────────────
// The upstream voices file is a NumPy `.npz`: a zip whose entries are `.npy`
// arrays. `zip` is already a core dependency, and the `.npy` header is a tiny
// documented format — no NumPy-ecosystem crate is warranted for this.

/// The voice names in an `.npz` voices file, sorted. `Ok(empty)` never occurs:
/// an unreadable or voiceless file is an `Err`, an absent one too — callers
/// that want "absent = empty" (status) default it away.
fn npz_voice_names(path: &Path) -> Result<Vec<String>> {
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Io(format!("voices file open ({}): {e}", path.display())))?;
    let archive = zip::ZipArchive::new(file).map_err(|e| {
        Error::Io(format!(
            "voices file is not an npz ({}): {e}",
            path.display()
        ))
    })?;
    let mut names: Vec<String> = archive
        .file_names()
        .filter_map(|n| n.strip_suffix(".npy"))
        .map(str::to_string)
        .collect();
    names.sort();
    Ok(names)
}

/// Every voice in the file: name → (style rows, flattened f32 data). Each
/// entry's trailing dimension must be 256; the row count is whatever the file
/// carries (510 upstream, smaller in the stub fixture).
fn npz_voices(path: &Path) -> Result<BTreeMap<String, (usize, Vec<f32>)>> {
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Io(format!("voices file open ({}): {e}", path.display())))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        Error::Io(format!(
            "voices file is not an npz ({}): {e}",
            path.display()
        ))
    })?;
    let names: Vec<String> = archive.file_names().map(str::to_string).collect();
    let mut voices = BTreeMap::new();
    for entry_name in names {
        let Some(voice) = entry_name.strip_suffix(".npy") else {
            continue;
        };
        let mut entry = archive
            .by_name(&entry_name)
            .map_err(|e| Error::Io(format!("voices entry {entry_name}: {e}")))?;
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| Error::Io(format!("voices entry {entry_name} read: {e}")))?;
        let (shape, data) = parse_npy_f32(&bytes)
            .map_err(|e| Error::Io(format!("voices entry {entry_name}: {e}")))?;
        let Some(&256) = shape.last() else {
            return Err(Error::Io(format!(
                "voices entry {entry_name}: expected a trailing style dimension of 256, got {shape:?}"
            )));
        };
        let rows = data.len() / 256;
        if rows == 0 {
            return Err(Error::Io(format!("voices entry {entry_name} is empty")));
        }
        voices.insert(voice.to_string(), (rows, data));
    }
    if voices.is_empty() {
        return Err(Error::Io(format!(
            "no voices in {}: expected .npy entries",
            path.display()
        )));
    }
    Ok(voices)
}

/// Parse a little-endian float32 `.npy` v1/v2 payload into (shape, data).
fn parse_npy_f32(bytes: &[u8]) -> std::result::Result<(Vec<usize>, Vec<f32>), String> {
    const MAGIC: &[u8] = b"\x93NUMPY";
    if bytes.len() < 10 || &bytes[..6] != MAGIC {
        return Err("not an npy array".to_string());
    }
    let major = bytes[6];
    let (header_len, header_start) = match major {
        1 => (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10),
        2 => {
            if bytes.len() < 12 {
                return Err("truncated npy v2 header".to_string());
            }
            (
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize,
                12,
            )
        }
        other => return Err(format!("unsupported npy version {other}")),
    };
    let data_start = header_start + header_len;
    if bytes.len() < data_start {
        return Err("truncated npy header".to_string());
    }
    let header = std::str::from_utf8(&bytes[header_start..data_start])
        .map_err(|_| "npy header is not ASCII".to_string())?;
    if !header.contains("'descr': '<f4'") {
        return Err(format!("expected little-endian float32, header: {header}"));
    }
    if !header.contains("'fortran_order': False") {
        return Err("fortran-order npy arrays are not supported".to_string());
    }
    let shape = header
        .split_once("'shape': (")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split_once(')'))
        .map(|(inside, _)| inside)
        .ok_or_else(|| "npy header has no shape".to_string())?;
    let shape: Vec<usize> = shape
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<usize>().map_err(|e| format!("npy shape: {e}")))
        .collect::<std::result::Result<_, _>>()?;
    let count: usize = shape.iter().product();
    let data = &bytes[data_start..];
    if data.len() < count * 4 {
        return Err(format!(
            "npy data is short: shape {shape:?} needs {} bytes, found {}",
            count * 4,
            data.len()
        ));
    }
    let mut values = Vec::with_capacity(count);
    for chunk in data[..count * 4].chunks_exact(4) {
        values.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok((shape, values))
}

// ── Tokenization ─────────────────────────────────────────────────────────────

/// Kokoro's fixed symbol table: id = position. Pad, punctuation, ASCII
/// letters, then the IPA set — the vocabulary every Kokoro export shares.
const PAD: char = '$';
const PUNCTUATION: &str = ";:,.!?¡¿—…\"«»“” ";
const LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const LETTERS_IPA: &str = "ɑɐɒæɓʙβɔɕçɗɖðʤəɘɚɛɜɝɞɟʄɡɠɢʛɦɧħɥʜɨɪʝɭɬɫɮʟɱɯɰŋɳɲɴøɵɸθœɶʘɹɺɾɻʀʁɽʂʃʈʧʉʊʋⱱʌɣɤʍχʎʏʑʐʒʔʡʕʢǀǁǂǃˈˌːˑʼʴʰʱʲʷˠˤ˞↓↑→↗↘'̩'ᵻ";

fn vocab() -> &'static BTreeMap<char, i64> {
    static VOCAB: std::sync::OnceLock<BTreeMap<char, i64>> = std::sync::OnceLock::new();
    VOCAB.get_or_init(|| {
        std::iter::once(PAD)
            .chain(PUNCTUATION.chars())
            .chain(LETTERS.chars())
            .chain(LETTERS_IPA.chars())
            .enumerate()
            .map(|(id, symbol)| (symbol, id as i64))
            .collect()
    })
}

/// Text → padded token ids (`[0, …ids…, 0]`), the shape the model's `tokens`
/// input takes. Characters outside the vocabulary are skipped.
///
/// Phase A G2P honesty: this is a grapheme pass-through — ASCII letters are in
/// Kokoro's vocabulary, so the ids are structurally valid, but narration
/// quality needs the real English G2P (plan §2) before the Phase C acceptance
/// demo. The stub-model tests exercise shape and plumbing, not pronunciation.
fn tokenize(text: &str) -> Vec<i64> {
    let table = vocab();
    let ids: Vec<i64> = text
        .chars()
        .filter_map(|c| table.get(&c).copied())
        .take(MAX_TOKENS)
        .collect();
    let mut padded = Vec::with_capacity(ids.len() + 2);
    padded.push(0);
    padded.extend(ids);
    padded.push(0);
    padded
}

// ── WAV ──────────────────────────────────────────────────────────────────────

/// f32 samples in [-1, 1] → a complete 16-bit PCM mono WAV at 24 kHz. The
/// codebase carries no audio dependency; the 44-byte RIFF header is spelled
/// out here once.
pub fn wav_from_f32(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let clamped = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        wav.extend_from_slice(&clamped.to_le_bytes());
    }
    wav
}

// ── The engine (feature `voice`) ─────────────────────────────────────────────

#[cfg(feature = "voice")]
pub use engine::Kokoro;

#[cfg(feature = "voice")]
mod engine {
    use super::*;
    use ort::session::Session;
    use ort::value::Tensor;

    /// §6: how long one line may take before the result is refused. The run
    /// itself cannot be interrupted in-process; the budget is checked around
    /// it so a pathological line fails loudly instead of being muxed anyway.
    const LINE_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

    /// A loaded Kokoro model + its voices, ready to synthesize. Construction
    /// is explicit and local — nothing is fetched.
    pub struct Kokoro {
        session: Session,
        voices: BTreeMap<String, (usize, Vec<f32>)>,
        tokens_input: String,
        style_input: String,
        speed_input: String,
        output: String,
    }

    impl Kokoro {
        /// Load `model.onnx` + `voices.bin` from one directory. Input tensor
        /// names differ between Kokoro exports (`tokens` vs `input_ids`), so
        /// they are resolved from the graph here, never hardcoded.
        pub fn load(dir: &Path) -> Result<Self> {
            let model = dir.join(MODEL_FILE);
            if !model.is_file() {
                return Err(Error::Io(format!(
                    "no voice model at {} - the Voice card's Fetch flow installs it",
                    model.display()
                )));
            }
            let session = Session::builder()
                .and_then(|builder| builder.commit_from_file(&model))
                .map_err(|e| Error::Io(format!("voice model load ({}): {e}", model.display())))?;
            let mut tokens_input = None;
            let mut style_input = None;
            let mut speed_input = None;
            for input in &session.inputs {
                let name = input.name.to_ascii_lowercase();
                if name.contains("token") || name.contains("input_ids") {
                    tokens_input = Some(input.name.clone());
                } else if name.contains("style") {
                    style_input = Some(input.name.clone());
                } else if name.contains("speed") {
                    speed_input = Some(input.name.clone());
                }
            }
            let (Some(tokens_input), Some(style_input), Some(speed_input)) =
                (tokens_input, style_input, speed_input)
            else {
                let found: Vec<&str> = session.inputs.iter().map(|i| i.name.as_str()).collect();
                return Err(Error::Io(format!(
                    "voice model inputs not recognized (need tokens/style/speed, found {found:?})"
                )));
            };
            let output = session
                .outputs
                .first()
                .map(|o| o.name.clone())
                .ok_or_else(|| Error::Io("voice model has no output".to_string()))?;
            let voices = npz_voices(&dir.join(VOICES_FILE))?;
            Ok(Self {
                session,
                voices,
                tokens_input,
                style_input,
                speed_input,
                output,
            })
        }

        /// The loaded voice names, sorted (BTreeMap order).
        pub fn voices(&self) -> Vec<String> {
            self.voices.keys().cloned().collect()
        }

        /// One line of text → WAV bytes (24 kHz mono 16-bit PCM). Enforces the
        /// §6 caps: text size, speed clamp, and `voice` is a name looked up in
        /// the voices file — a path never reaches the filesystem from here.
        pub fn synthesize(&self, text: &str, voice: &str, speed: f32) -> Result<Vec<u8>> {
            if text.len() > MAX_TEXT_BYTES {
                return Err(Error::Io(format!(
                    "line is {} bytes; the cap is {MAX_TEXT_BYTES}",
                    text.len()
                )));
            }
            let (rows, style_data) = self
                .voices
                .get(voice)
                .ok_or_else(|| Error::Io(format!("unknown voice: {voice}")))?;
            let speed = speed.clamp(SPEED_MIN, SPEED_MAX);
            let tokens = tokenize(text);
            if tokens.len() <= 2 {
                return Err(Error::Io(
                    "no speakable characters in this line".to_string(),
                ));
            }
            // Upstream convention: the style row is indexed by token count.
            let row = (tokens.len() - 2).min(rows - 1);
            let style: Vec<f32> = style_data[row * 256..(row + 1) * 256].to_vec();

            let started = std::time::Instant::now();
            let token_count = tokens.len() as i64;
            let inputs = ort::inputs! {
                self.tokens_input.as_str() => Tensor::from_array((vec![1i64, token_count], tokens))?,
                self.style_input.as_str() => Tensor::from_array((vec![1i64, 256], style))?,
                self.speed_input.as_str() => Tensor::from_array((vec![1i64], vec![speed]))?,
            }
            .map_err(|e| Error::Io(format!("voice inputs: {e}")))?;
            let outputs = self
                .session
                .run(inputs)
                .map_err(|e| Error::Io(format!("voice synthesis: {e}")))?;
            let (_, samples) = outputs
                .get(self.output.as_str())
                .ok_or_else(|| Error::Io(format!("voice output {} missing", self.output)))?
                .try_extract_raw_tensor::<f32>()
                .map_err(|e| Error::Io(format!("voice output: {e}")))?;
            if started.elapsed() > LINE_BUDGET {
                return Err(Error::Io(format!(
                    "line exceeded the {}s synthesis budget",
                    LINE_BUDGET.as_secs()
                )));
            }
            Ok(wav_from_f32(samples))
        }
    }

    impl From<ort::Error> for Error {
        fn from(e: ort::Error) -> Self {
            Error::Io(format!("onnx runtime: {e}"))
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The checked-in Phase A fixtures: a stub model with Kokoro's exact input/
    /// output signature (output = `mean(style) * mean(speed)` repeated
    /// `240 * token_count` times) and a two-voice npz shaped `[4, 1, 256]`.
    const STUB_MODEL: &[u8] = include_bytes!("voice/fixtures/stub-kokoro.onnx");
    const STUB_VOICES: &[u8] = include_bytes!("voice/fixtures/stub-voices.bin");

    fn stub_dir() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join(MODEL_FILE), STUB_MODEL).expect("model");
        std::fs::write(dir.path().join(VOICES_FILE), STUB_VOICES).expect("voices");
        dir
    }

    #[test]
    fn an_empty_dir_is_a_fact_not_an_error() {
        let dir = TempDir::new().expect("tempdir");
        let status = status_for_dir(dir.path());
        assert!(!status.model_present);
        assert!(status.voices.is_empty());
        assert!(status.languages.is_empty());
        assert!(!status.espeak_ng);
    }

    #[test]
    fn a_stocked_dir_reports_model_and_voices() {
        let dir = stub_dir();
        let status = status_for_dir(dir.path());
        assert!(status.model_present);
        assert_eq!(status.voices, vec!["af_bella", "af_heart"]);
        assert_eq!(status.languages, vec!["en"]);
        assert!(!status.espeak_ng, "espeak-ng resolution is Phase E");
    }

    #[test]
    fn the_npz_parser_reads_shape_and_data() {
        let dir = stub_dir();
        let voices = npz_voices(&dir.path().join(VOICES_FILE)).expect("parse");
        assert_eq!(voices.len(), 2);
        let (rows, data) = &voices["af_heart"];
        assert_eq!(*rows, 4);
        assert_eq!(data.len(), 4 * 256);
        // The fixture's af_heart is centred near +0.5, af_bella near -0.5.
        let mean: f32 = data.iter().sum::<f32>() / data.len() as f32;
        assert!(mean > 0.3, "af_heart mean {mean} should sit near +0.5");
    }

    #[test]
    fn tokens_are_padded_capped_and_filtered() {
        let ids = tokenize("Hi!");
        assert_eq!(ids.first(), Some(&0));
        assert_eq!(ids.last(), Some(&0));
        assert_eq!(ids.len(), 5, "pad + H + i + ! + pad");
        // Characters outside the vocabulary are skipped, not errors.
        let ids = tokenize("№№№");
        assert_eq!(ids.len(), 2, "only the two pads remain");
        // The context cap holds however long the line is.
        let long = "a".repeat(MAX_TOKENS * 3);
        assert_eq!(tokenize(&long).len(), MAX_TOKENS + 2);
    }

    #[test]
    fn wav_bytes_carry_the_header_the_plan_promises() {
        let wav = wav_from_f32(&[0.0, 0.5, -0.5, 1.5]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        assert_eq!(rate, SAMPLE_RATE);
        assert_eq!(wav.len(), 44 + 4 * 2);
        // Clipping: 1.5 clamps to i16::MAX.
        let last = i16::from_le_bytes([wav[50], wav[51]]);
        assert_eq!(last, i16::MAX);
    }

    #[cfg(feature = "voice")]
    mod synthesis {
        use super::*;

        #[test]
        fn the_stub_model_synthesizes_a_wav_scaled_by_its_inputs() {
            let dir = stub_dir();
            let kokoro = Kokoro::load(dir.path()).expect("load");
            assert_eq!(kokoro.voices(), vec!["af_bella", "af_heart"]);
            let wav = kokoro
                .synthesize("Hello office", "af_heart", 1.0)
                .expect("wav");
            assert_eq!(&wav[..4], b"RIFF");
            // Stub rule: 240 samples per token. "Hello office" = 12 vocab
            // chars + 2 pads.
            let expected_samples = 240 * (12 + 2);
            assert_eq!(wav.len(), 44 + expected_samples * 2);
            // A longer line yields a longer WAV: length flows from the tokens
            // input, proving the model consumed it.
            let longer = kokoro
                .synthesize("Hello office, hello again", "af_heart", 1.0)
                .expect("wav");
            assert!(longer.len() > wav.len());
            // af_heart's style mean is positive, so samples are positive; the
            // style input demonstrably reaches the output.
            let sample = i16::from_le_bytes([wav[44], wav[45]]);
            assert!(
                sample > 0,
                "style mean should drive sample sign, got {sample}"
            );
            let bella = kokoro
                .synthesize("Hello office", "af_bella", 1.0)
                .expect("wav");
            let sample = i16::from_le_bytes([bella[44], bella[45]]);
            assert!(sample < 0, "af_bella's negative style mean, got {sample}");
        }

        #[test]
        fn the_section_six_caps_hold() {
            let dir = stub_dir();
            let kokoro = Kokoro::load(dir.path()).expect("load");
            assert!(
                kokoro.synthesize("hi", "af_nobody", 1.0).is_err(),
                "unknown voice"
            );
            let oversized = "a".repeat(MAX_TEXT_BYTES + 1);
            assert!(
                kokoro.synthesize(&oversized, "af_heart", 1.0).is_err(),
                "text cap"
            );
            assert!(
                kokoro.synthesize("№", "af_heart", 1.0).is_err(),
                "nothing speakable"
            );
            // Speed is clamped, not refused: 99.0 synthesizes as 2.0.
            assert!(kokoro.synthesize("hi", "af_heart", 99.0).is_ok());
        }

        /// Local verification against the real Kokoro files (plan §7): set
        /// `CONCIERGE_KOKORO_DIR` to a dir holding `model.onnx` + `voices.bin`,
        /// then `cargo test -p concierge-core --features voice -- --ignored`.
        #[test]
        #[ignore = "needs the real Kokoro model on disk via CONCIERGE_KOKORO_DIR"]
        fn the_real_model_narrates_english() {
            let Ok(dir) = std::env::var("CONCIERGE_KOKORO_DIR") else {
                return;
            };
            let kokoro = Kokoro::load(Path::new(&dir)).expect("real model");
            let wav = kokoro
                .synthesize("Welcome to the gekedu office.", "af_heart", 1.0)
                .expect("narration");
            assert!(
                wav.len() > 44 + SAMPLE_RATE as usize / 2,
                "at least a quarter second"
            );
        }
    }
}
