//! Download metadata and lifecycle helpers for KlangAI's Pianissimo
//! checkpoints, one per [`PianissimoModel`]. Each has a per-platform artifact
//! (see [`active`]):
//!
//! - Swedish on macOS: our Core ML conversion (`pianissimo-sv-coreml`), one zip
//!   archive (Klang publishes no Swedish Core ML build).
//! - Norwegian (Bokmål) on macOS: KlangAI's official compiled Core ML build
//!   (`pianissimo-no-coreml`), on Windows its ONNX int8 export
//!   (`pianissimo-no-onnx`), individually downloaded files.
//! - Danish on macOS: KlangAI's official compiled Core ML build
//!   (`pianissimo-da-coreml`), individually downloaded files.
//! - Windows: KlangAI's official ONNX int8 export (`pianissimo-sv-onnx`,
//!   `pianissimo-da-onnx`), individually downloaded files.
//!
//! File-list artifacts are pinned to a Hugging Face commit. The checkpoints are
//! distributed by Klang AI AB under the Creative Commons Attribution 4.0
//! International license (CC BY 4.0):
//! <https://creativecommons.org/licenses/by/4.0/>. Model cards and attribution:
//! <https://huggingface.co/KlangAI/pianissimo-sv>,
//! <https://huggingface.co/KlangAI/pianissimo-da>.
//!
//! Every artifact has pinned SHA-256 digests. It is downloaded (and, for an
//! archive, extracted) into a temporary directory next to the final location,
//! verified file by file against the manifest, and only then renamed to
//! `<models dir>/<model id>-<revision>/` so an interrupted install can
//! never leave a half-populated model directory behind.
//!
//! Developers can point `SAGASCRIPT_PIANISSIMO_MODEL_DIR` (Swedish) or
//! `SAGASCRIPT_PIANISSIMO_DA_MODEL_DIR` (Danish) or
//! `SAGASCRIPT_PIANISSIMO_NO_MODEL_DIR` (Norwegian) at an existing model directory;
//! downloads and hash verification are then skipped (the directory must still
//! contain the manifest's required items).

use std::path::{Component, Path, PathBuf};

use tracing::{info, warn};

use crate::download::{
    download_to_path, prepare_existing_artifact_async, run_blocking, verify_file_with_stamp,
    DownloadIntegrity, ExistingArtifact,
};
use crate::error::DictationError;
use crate::models::PianissimoModel;
use crate::path_scrub::scrub_paths;
use crate::transcription::model::models_dir;

/// Stable model family id; the installed directory and the id sent to the
/// engine host append the revision (`pianissimo-sv-coreml-<revision>`).
pub const MODEL_ID: &str = "pianissimo-sv-coreml";

/// Model family id of the Windows ONNX artifact.
pub(crate) const ONNX_MODEL_ID: &str = "pianissimo-sv-onnx";

/// Model family ids of the Danish artifacts (macOS, Windows).
pub(crate) const DA_MODEL_ID: &str = "pianissimo-da-coreml";
pub(crate) const DA_ONNX_MODEL_ID: &str = "pianissimo-da-onnx";

/// Licence and attribution for both Swedish artifacts.
pub(crate) const ATTRIBUTION: &str = "Pianissimo by Klang AI AB, CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/); https://huggingface.co/KlangAI/pianissimo-sv";

/// Model family ids of the Norwegian artifacts (macOS, Windows).
pub(crate) const NO_MODEL_ID: &str = "pianissimo-no-coreml";
pub(crate) const NO_ONNX_MODEL_ID: &str = "pianissimo-no-onnx";

/// Licence and attribution for both Norwegian artifacts.
pub(crate) const NO_ATTRIBUTION: &str = "Pianissimo for Norwegian by Klang AI AB, CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/); https://huggingface.co/KlangAI/pianissimo-no";

/// Licence and attribution for both Danish artifacts.
pub(crate) const DA_ATTRIBUTION: &str = "Pianissimo for Danish by Klang AI AB, CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/); https://huggingface.co/KlangAI/pianissimo-da";

/// Environment override (development): use this existing Swedish model directory.
pub const MODEL_DIR_ENV: &str = "SAGASCRIPT_PIANISSIMO_MODEL_DIR";

/// Environment override (development): use this existing Danish model directory.
pub const DA_MODEL_DIR_ENV: &str = "SAGASCRIPT_PIANISSIMO_DA_MODEL_DIR";

/// Environment override (development): use this existing Norwegian model directory.
pub const NO_MODEL_DIR_ENV: &str = "SAGASCRIPT_PIANISSIMO_NO_MODEL_DIR";

/// The development override variable for `model`.
pub fn model_dir_env(model: PianissimoModel) -> &'static str {
    match model {
        PianissimoModel::Swedish => MODEL_DIR_ENV,
        PianissimoModel::Danish => DA_MODEL_DIR_ENV,
        PianissimoModel::Norwegian => NO_MODEL_DIR_ENV,
    }
}

/// Old NeMo-Speech.cpp artifacts removed on install and on explicit deletion.
const LEGACY_GGUF_FILENAME: &str = "pianissimo-sv-q8-melfix.gguf";
const LEGACY_NEMO_FILENAME: &str = "pianissimo-sv.nemo";

/// Directory (inside the model directory) holding verification stamps. Stamps
/// live outside the `.mlpackage` bundles so Core ML never sees foreign files.
/// Attribution notice inside an installed model directory.
const ATTRIBUTION_FILE: &str = "LICENSE-and-attribution.txt";

const STAMP_DIR: &str = ".verified";

/// Core ML packages the engine host loads, plus the vocabulary. A model
/// directory must contain all of these to be usable.
pub(crate) const REQUIRED_ITEMS: [&str; 5] = [
    "Preprocessor.mlpackage",
    "Encoder.mlpackage",
    "Decoder.mlpackage",
    "JointDecisionv3.mlpackage",
    "parakeet_vocab.json",
];

/// Compiled Core ML models the engine host loads as they are (Klang's
/// FluidAudio-layout build), plus the vocabulary.
pub(crate) const COMPILED_REQUIRED_ITEMS: [&str; 5] = [
    "Preprocessor.mlmodelc",
    "Encoder.mlmodelc",
    "Decoder.mlmodelc",
    "JointDecisionv3.mlmodelc",
    "parakeet_vocab.json",
];

/// Files the ONNX engine host loads from the model directory.
pub(crate) const ONNX_REQUIRED_ITEMS: [&str; 5] = [
    "encoder-model.int8.onnx",
    "decoder_joint-model.int8.onnx",
    "nemo128.onnx",
    "vocab.txt",
    "config.json",
];

/// One expected file inside the extracted archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestFile {
    /// Forward-slash path relative to the model directory.
    pub path: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

impl ManifestFile {
    pub const fn integrity(&self) -> DownloadIntegrity {
        DownloadIntegrity {
            sha256: self.sha256,
            size: self.size,
        }
    }
}

/// Where the manifest's files come from.
#[derive(Debug, Clone, Copy)]
pub enum ModelSource {
    /// One zip archive with a pinned digest; `files` describes its contents.
    Archive {
        url: &'static str,
        archive: DownloadIntegrity,
    },
    /// Individual files, each fetched from `<base_url>/<path>`.
    Files { base_url: &'static str },
}

/// Immutable description of one published model artifact.
#[derive(Debug, Clone, Copy)]
pub struct ModelManifest {
    pub model_id: &'static str,
    pub revision: &'static str,
    pub source: ModelSource,
    pub files: &'static [ManifestFile],
    /// Items (files or directories) the engine host loads; a developer override
    /// directory must contain all of them.
    pub required_items: &'static [&'static str],
    /// Licence and attribution line surfaced in status output.
    pub attribution: &'static str,
}

impl ModelManifest {
    /// `<model id>-<revision>`: installed directory name and the `model_id`
    /// announced to the engine host.
    pub fn versioned_id(&self) -> String {
        format!("{}-{}", self.model_id, self.revision)
    }

    /// Installed size in bytes.
    pub fn installed_size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    /// Bytes to download: the archive, or the sum of the files.
    pub fn download_size(&self) -> u64 {
        match self.source {
            ModelSource::Archive { archive, .. } => archive.size,
            ModelSource::Files { .. } => self.installed_size(),
        }
    }

    /// Download URL of one manifest file (file-list sources only).
    pub fn file_url(&self, file: &ManifestFile) -> Option<String> {
        match self.source {
            ModelSource::Files { base_url } => Some(format!("{base_url}/{}", file.path)),
            ModelSource::Archive { .. } => None,
        }
    }

    /// True while the constants still hold the unpublished placeholder digests.
    pub fn is_placeholder(&self) -> bool {
        match self.source {
            ModelSource::Archive { archive, .. } => archive.sha256.bytes().all(|b| b == b'0'),
            ModelSource::Files { .. } => self
                .files
                .iter()
                .any(|file| file.sha256.bytes().all(|b| b == b'0')),
        }
    }
}

/// Manifest of `model` for Windows (`windows`, the ONNX int8 file set) or
/// macOS (Core ML).
pub fn manifest(model: PianissimoModel, windows: bool) -> &'static ModelManifest {
    match (model, windows) {
        (PianissimoModel::Swedish, false) => &MANIFEST,
        (PianissimoModel::Swedish, true) => &ONNX_MANIFEST,
        (PianissimoModel::Danish, false) => &DA_MANIFEST,
        (PianissimoModel::Danish, true) => &DA_ONNX_MANIFEST,
        (PianissimoModel::Norwegian, false) => &NO_MANIFEST,
        (PianissimoModel::Norwegian, true) => &NO_ONNX_MANIFEST,
    }
}

/// Manifest of `model` for the current platform.
pub fn active(model: PianissimoModel) -> &'static ModelManifest {
    manifest(model, cfg!(target_os = "windows"))
}

/// The published artifact: our Core ML conversion of Klang Pianissimo (CC BY 4.0), revision r1,
/// hosted on Hugging Face and pinned to an immutable commit. Produced by
/// `scripts/pianissimo-coreml/` (see its README); sizes and SHA-256 generated from the archive.
pub(crate) const MANIFEST: ModelManifest = ModelManifest {
    model_id: MODEL_ID,
    revision: "r1",
    source: ModelSource::Archive {
        url: "https://huggingface.co/magnusgille/pianissimo-sv-coreml/resolve/6e33b64e174330a13bd61b9e40cfef7cfa2d28ce/pianissimo-sv-coreml-r1.zip",
        archive: DownloadIntegrity {
            sha256: "4f2b7456f2c29e5325deefd99db36ebe713f17d479a15e10ce099215ec17babe",
            size: 637642054,
        },
    },
    required_items: &REQUIRED_ITEMS,
    attribution: ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "Decoder.mlpackage/Data/com.apple.CoreML/model.mlmodel",
            size: 12030,
            sha256: "e435cb83c473cad193b41a286cf9b7fe769aea5694ccab2a920aba6f8b67f716",
        },
        ManifestFile {
            path: "Decoder.mlpackage/Data/com.apple.CoreML/weights/weight.bin",
            size: 23604992,
            sha256: "9e34a5cc5da3477cf0e49126f55d4754a6a332b5df52a22812d6ddbd84af0e39",
        },
        ManifestFile {
            path: "Decoder.mlpackage/Manifest.json",
            size: 617,
            sha256: "11b04a6c4199b9cd0cf252b9acb99398b432dcf0f3f4cff39985c0fc788eefbe",
        },
        ManifestFile {
            path: "Encoder.mlpackage/Data/com.apple.CoreML/model.mlmodel",
            size: 1147431,
            sha256: "994cb4b612993e1342cfa2ec01a457e249ff12a989e19f765158e8b0f4c29745",
        },
        ManifestFile {
            path: "Encoder.mlpackage/Data/com.apple.CoreML/weights/weight.bin",
            size: 598079680,
            sha256: "2e3faba772246a8099720e4a75051b8ff94438703340feafd412c0305c55802f",
        },
        ManifestFile {
            path: "Encoder.mlpackage/Manifest.json",
            size: 617,
            sha256: "b69acb955cdfff40b5ba9ed6c0a7f830459ff66a42a90921995c58a274938844",
        },
        ManifestFile {
            path: "JointDecisionv3.mlpackage/Data/com.apple.CoreML/model.mlmodel",
            size: 10910,
            sha256: "da5c72b90912c05bba6675a3f7a5f5de79be55a7a16e51834acc5587c6205b1a",
        },
        ManifestFile {
            path: "JointDecisionv3.mlpackage/Data/com.apple.CoreML/weights/weight.bin",
            size: 12642764,
            sha256: "1f841daf3a6ce483ac136cd7a5e48d6071543e7c5eddcbba4525bda74695cb61",
        },
        ManifestFile {
            path: "JointDecisionv3.mlpackage/Manifest.json",
            size: 617,
            sha256: "3e4c032878210899a8c7ca2faed2f8c64232e8051cced7da7c0901f255d97888",
        },
        ManifestFile {
            path: "LICENSE-and-attribution.txt",
            size: 1519,
            sha256: "120ec444d3f3ba73fb9acbbb6f0a978e3d21da59c32b5529e75525e05404fb3d",
        },
        ManifestFile {
            path: "Preprocessor.mlpackage/Data/com.apple.CoreML/model.mlmodel",
            size: 18124,
            sha256: "0a52730e0e7bf579828368620bbd3007cbcdb6bbfc1cb623f048ae7f5b804db5",
        },
        ManifestFile {
            path: "Preprocessor.mlpackage/Data/com.apple.CoreML/weights/weight.bin",
            size: 1953088,
            sha256: "c69139820fc62c199f92c83d2c97458f8aaff337e5026abd9606ff03ba52b8e1",
        },
        ManifestFile {
            path: "Preprocessor.mlpackage/Manifest.json",
            size: 617,
            sha256: "ee1c3a7783cff2a4b3c9b7b67058b71c47f78bc152b333e91181aabc0fc0ab7e",
        },
        ManifestFile {
            path: "manifest.json",
            size: 6367,
            sha256: "004aa7b0153b9ffe16ec65ad790b97c4d25b4d22ed60e59b685fa1dfaa6b4b94",
        },
        ManifestFile {
            path: "parakeet_vocab.json",
            size: 159467,
            sha256: "bcc938d57eb0b26a6d69e5be1f367c97767d8e91484f42fcc814948e662d04a8",
        },
    ],
};

/// Windows-on-ARM artifact: KlangAI's official ONNX int8 export, pinned to an
/// immutable Hugging Face commit (CC BY 4.0, Klang AI AB). Only the int8 encoder
/// and decoder/joint are fetched; `nemo128.onnx` is the mel front end.
pub(crate) const ONNX_MANIFEST: ModelManifest = ModelManifest {
    model_id: ONNX_MODEL_ID,
    revision: "32118e6",
    source: ModelSource::Files {
        base_url: "https://huggingface.co/KlangAI/pianissimo-sv-onnx/resolve/32118e6c01a88e3c4b4b735971195303a88d21ce",
    },
    required_items: &ONNX_REQUIRED_ITEMS,
    attribution: ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "config.json",
            size: 116,
            sha256: "f19eee59d2ba995f6d5cdb164e30dd64d2a8b7ed0ce9f2198ab68a5467445694",
        },
        ManifestFile {
            path: "decoder_joint-model.int8.onnx",
            size: 30025652,
            sha256: "0f9213242acd8874f2717c5e3cdb888d4e7673ddf3abb9ee3a2fd2eaf0acdd03",
        },
        ManifestFile {
            path: "encoder-model.int8.onnx",
            size: 630313965,
            sha256: "13288a5f4f009bf6bf8a3260044d098f6922e8caf1c564521d4962fa5749f66c",
        },
        ManifestFile {
            path: "nemo128.onnx",
            size: 138824,
            sha256: "5b4a84c52eeaa615dc46d781cc7e4598f9b432184831d57493c48adcd01371a9",
        },
        ManifestFile {
            path: "vocab.txt",
            size: 93939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        },
    ],
};

/// Danish on macOS: KlangAI's official Core ML build (8-bit palettized encoder,
/// compiled `.mlmodelc`, FluidAudio layout with 15 s windows), pinned to an
/// immutable Hugging Face commit (CC BY 4.0, Klang AI AB). The engine host loads
/// the compiled models directly. Klang's `parakeet_vocab.json` marks word starts
/// with a space instead of `▁`; the host normalizes that when it loads.
pub(crate) const DA_MANIFEST: ModelManifest = ModelManifest {
    model_id: DA_MODEL_ID,
    revision: "9e6213c",
    source: ModelSource::Files {
        base_url: "https://huggingface.co/KlangAI/pianissimo-da-coreml/resolve/9e6213c13d3a91b87f8e4a2310ac77bec45e54ef",
    },
    required_items: &COMPILED_REQUIRED_ITEMS,
    attribution: DA_ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "Decoder.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "7bba8f05f6cbd328b5a2d853a7ec552a0538e5e1b614c5755d84b4a0a14d1fad",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/coremldata.bin",
            size: 560,
            sha256: "5f5d73300252cf66a6a229017f7392133f9a91220f401f279e361d63ab9799a9",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/model.mil",
            size: 13116,
            sha256: "d709c111a8050f956c2e0bef8151201ce46788b3318c8ea99fbcf1d465cb4c71",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/weights/weight.bin",
            size: 23604992,
            sha256: "1cd3cef64f2e7d4777dff911e319c53a3c290dc66920bdd0981c1a0e3b7f399a",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "34c1ab900ad3d7631422d7f1be892b768c23db93e39eef95ab824f6dd8ca2efd",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/coremldata.bin",
            size: 484,
            sha256: "8cbaf7da3433a93afb44130c18a36825d9668a706897df38aea58abfb34d98b2",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/model.mil",
            size: 960233,
            sha256: "c276c85e4a898100fb4d3bef2c90b7c5ec8a4ad82f454e90fb46a23e759cb7ff",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/weights/weight.bin",
            size: 593445952,
            sha256: "01b7c312d3279119cac5c651dbb8181231e173da44b6046dafd7c9b1eaa58e0a",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "2fe2c04a97cf60d66487ebf243c06f387ec92893775af5faa81ea5d9f9725445",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/coremldata.bin",
            size: 597,
            sha256: "399ff3c28224538afbbb116fefdae7aa8f38188eb2e55c6db95e685d9d058e4a",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/model.mil",
            size: 11783,
            sha256: "2b1858c5a3c5648b9145a9dc4ff8710ca9ed6e78e214f80bd5be466bc9de210a",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/weights/weight.bin",
            size: 12642764,
            sha256: "18d70720039884a14639f5543b7e355a9c2ba97b59408de3a51326d0eaf1ddd8",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "c9beeb989c8d66f8be11df59bc6df277ec76cee404f6865b46243835ef562f6d",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/coremldata.bin",
            size: 486,
            sha256: "dbde3f2300842c1fd51ef3ff948a0bcffe65ffd2dca10707f2509f32c1d65b1d",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/metadata.json",
            size: 2841,
            sha256: "2a98699e22d279dd37fa1d238aeb1c6db1df0d6fad687775324157689d8f3acf",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/model.mil",
            size: 28181,
            sha256: "4b8518a956450fec57f06c2a21bdffc26973f7f1fa6842fb38fe917f896b6b93",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/weights/weight.bin",
            size: 491072,
            sha256: "129b76e3aeafa8afa3ea76d995b964b145fe83700d579f6ff42c4c38fa0968ea",
        },
        ManifestFile {
            path: "parakeet_vocab.json",
            size: 151122,
            sha256: "7ec60e05f1b24480736ec0eed40900f4626bce1fa9a60fd700ec7e2a59198735",
        },
    ],
};

/// Danish on Windows on ARM: KlangAI's official ONNX int8 export, pinned to an
/// immutable Hugging Face commit (CC BY 4.0, Klang AI AB). Same file set and
/// shapes as the Swedish export; its decoder keeps the LSTM in fp16.
pub(crate) const DA_ONNX_MANIFEST: ModelManifest = ModelManifest {
    model_id: DA_ONNX_MODEL_ID,
    revision: "07f0f28",
    source: ModelSource::Files {
        base_url: "https://huggingface.co/KlangAI/pianissimo-da-onnx/resolve/07f0f281017b06158012e463a60ee0e9b4817cab",
    },
    required_items: &ONNX_REQUIRED_ITEMS,
    attribution: DA_ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "config.json",
            size: 116,
            sha256: "f19eee59d2ba995f6d5cdb164e30dd64d2a8b7ed0ce9f2198ab68a5467445694",
        },
        ManifestFile {
            path: "decoder_joint-model.int8.onnx",
            size: 53639765,
            sha256: "90035d9a36a8fb3aacb6ae5ce8bf03c1505566fae0b35ec5306d36bc9078655a",
        },
        ManifestFile {
            path: "encoder-model.int8.onnx",
            size: 630313965,
            sha256: "c24b31ad20d0ca17f7fda376edd36f2c3384fe3da2d55f25986a5cb190c7753d",
        },
        ManifestFile {
            path: "nemo128.onnx",
            size: 138824,
            sha256: "5b4a84c52eeaa615dc46d781cc7e4598f9b432184831d57493c48adcd01371a9",
        },
        ManifestFile {
            path: "vocab.txt",
            size: 93939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        },
    ],
};

/// Norwegian on macOS: KlangAI's official Core ML build (8-bit palettized
/// encoder, compiled `.mlmodelc`, FluidAudio layout), pinned to an immutable
/// Hugging Face commit (CC BY 4.0, Klang AI AB). The encoder has Bokmål
/// (prompt 103) built in, so the four-model layout decodes Bokmål exactly like
/// the other languages; the separate `Prompt` model (Nynorsk) is not fetched.
pub(crate) const NO_MANIFEST: ModelManifest = ModelManifest {
    model_id: NO_MODEL_ID,
    revision: "d93fe7c",
    source: ModelSource::Files {
        base_url: "https://huggingface.co/KlangAI/pianissimo-no-coreml/resolve/d93fe7c49d87ab03355507324a58118990a025a3",
    },
    required_items: &COMPILED_REQUIRED_ITEMS,
    attribution: NO_ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "Decoder.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "2f9c4f1ca8c41d5b96c216a73275578f90d8671c6471ca581f9e31d8988d9ec1",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/coremldata.bin",
            size: 582,
            sha256: "a4affec3ec30eee0cafa90da8b89d0ca3186a3e62c781f839c29586b9a065327",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/model.mil",
            size: 13115,
            sha256: "dc8e78f3c8f019a3060e276c6042986060280f6d11aa5abde6db829d37199993",
        },
        ManifestFile {
            path: "Decoder.mlmodelc/weights/weight.bin",
            size: 23604992,
            sha256: "9ea2a3575af249844dce0f1e60627a09931f3e3d87f4618a830aa013e4a2b841",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "8676b7e530ff0a9935d08e86050dd1ee654d1f33fe02d48d048ac07a9c4b61c4",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/coremldata.bin",
            size: 539,
            sha256: "6a8985e95f933baed69408f122d438a12d9fe5a4f72bda0249bb983d8efde6a7",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/model.mil",
            size: 964337,
            sha256: "8acf1031248d68f89bbdcecf8de4a39bacbf305cc59b36d2d8a50f7afcb4e735",
        },
        ManifestFile {
            path: "Encoder.mlmodelc/weights/weight.bin",
            size: 601840960,
            sha256: "44f9553f21e6b75bf172ce6425b5c2f994d92193410119c00f09e6720049b51b",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "2152fd8f064f5a1a37e57928f6b1cd1af91c8bb441efd9c3ee7e9cddbbb71993",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/coremldata.bin",
            size: 619,
            sha256: "d5e90b657e5dc600c3f1d63bfb44a9830b80d77909db34069f26ef5a2be18b3c",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/model.mil",
            size: 11782,
            sha256: "da0da53fbd6acd2532f97b6488766ab1f04f2ab9a192153ac3acaecb2441e91a",
        },
        ManifestFile {
            path: "JointDecisionv3.mlmodelc/weights/weight.bin",
            size: 12642764,
            sha256: "36b48aca3ed8e0750c6b02ac2d6ca549e28eb4518d0618fe8dc4003b31e403a7",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/analytics/coremldata.bin",
            size: 243,
            sha256: "c27aec9bb2c036c446b2437cc7b56efa24d46bca82e0276bbf05e36abd207e5e",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/coremldata.bin",
            size: 521,
            sha256: "52bb8675d11867e13d0350692884ef7c4b841e983925c122a9a419f48ff7d932",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/model.mil",
            size: 26318,
            sha256: "5a1c1e18e12ef020d578fd9269294c989fe74afaf479abea31dfe1c9e90143aa",
        },
        ManifestFile {
            path: "Preprocessor.mlmodelc/weights/weight.bin",
            size: 592384,
            sha256: "d374edc6e5cdb6e0429cfee7cc43b3a899150c3c3ebc24edcfb460046a3a9bf1",
        },
        ManifestFile {
            path: "parakeet_vocab.json",
            size: 151122,
            sha256: "7ec60e05f1b24480736ec0eed40900f4626bce1fa9a60fd700ec7e2a59198735",
        },
    ],
};

/// Norwegian on Windows on ARM: KlangAI's official ONNX int8 export, pinned to
/// an immutable Hugging Face commit (CC BY 4.0, Klang AI AB). The encoder has
/// Bokmål built in; `prompt.onnx` (Nynorsk) is not fetched.
pub(crate) const NO_ONNX_MANIFEST: ModelManifest = ModelManifest {
    model_id: NO_ONNX_MODEL_ID,
    revision: "787efb7",
    source: ModelSource::Files {
        base_url: "https://huggingface.co/KlangAI/pianissimo-no-onnx/resolve/787efb7be7493f05df20fa8693772d68ce1f3304",
    },
    required_items: &ONNX_REQUIRED_ITEMS,
    attribution: NO_ATTRIBUTION,
    files: &[
        ManifestFile {
            path: "config.json",
            size: 261,
            sha256: "abe9e29a004fa73f0bf7196990b79f0208df42f2869d7a44fa987d17caef5637",
        },
        ManifestFile {
            path: "decoder_joint-model.int8.onnx",
            size: 53639765,
            sha256: "073abf9dfd0ce7b6599dd601d42282b2f080da10afae634f2c7989b153295314",
        },
        ManifestFile {
            path: "encoder-model.int8.onnx",
            size: 648153975,
            sha256: "dda868690225e5348ac1c2cc31957959afe1970119bd6542559f6845a111309a",
        },
        ManifestFile {
            path: "nemo128.onnx",
            size: 138824,
            sha256: "5b4a84c52eeaa615dc46d781cc7e4598f9b432184831d57493c48adcd01371a9",
        },
        ManifestFile {
            path: "vocab.txt",
            size: 93939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        },
    ],
};

// ---- locations ------------------------------------------------------------

/// Developer override directory, when set and non-empty. Honored only in
/// development builds (see [`super::dev_overrides`]); release builds always
/// use the manifest-verified download.
pub fn override_dir(model: PianissimoModel) -> Option<PathBuf> {
    super::dev_overrides::env_override(model_dir_env(model)).map(PathBuf::from)
}

/// Installed model directory for `manifest` under `models`.
pub(crate) fn installed_dir_in(manifest: &ModelManifest, models: &Path) -> PathBuf {
    models.join(manifest.versioned_id())
}

/// Directory the engine host should load: the override, else the installed
/// directory in the shared model cache.
pub fn model_dir(model: PianissimoModel) -> PathBuf {
    override_dir(model).unwrap_or_else(|| installed_dir_in(active(model), &models_dir()))
}

/// Id announced to the engine host in `load` (`<model id>-<rev>`).
pub fn model_id(model: PianissimoModel) -> String {
    active(model).versioned_id()
}

/// Bytes to download (the archive, or all files).
pub fn download_size_bytes(model: PianissimoModel) -> u64 {
    active(model).download_size()
}

/// Bytes on disk once installed.
pub fn installed_size_bytes(model: PianissimoModel) -> u64 {
    active(model).installed_size()
}

/// Whether the dev override is active (downloads/deletes are then no-ops).
pub fn is_overridden(model: PianissimoModel) -> bool {
    override_dir(model).is_some()
}

// ---- presence and verification -------------------------------------------

fn override_is_usable(manifest: &ModelManifest, dir: &Path) -> bool {
    manifest
        .required_items
        .iter()
        .all(|item| dir.join(item).exists())
}

fn is_downloaded_in(manifest: &ModelManifest, dir: &Path) -> bool {
    if manifest.is_placeholder() {
        return false;
    }
    manifest.files.iter().all(|file| {
        std::fs::metadata(dir.join(file.path))
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.size)
    })
}

/// Fast presence check for model listings (existence + size of every manifest
/// file). Hash verification happens through [`verify_downloaded`].
pub fn is_downloaded(model: PianissimoModel) -> bool {
    let manifest = active(model);
    match override_dir(model) {
        Some(dir) => override_is_usable(manifest, &dir),
        None => {
            let models = models_dir();
            recover_in(manifest, &models);
            is_downloaded_in(manifest, &installed_dir_in(manifest, &models))
        }
    }
}

fn stamp_path_for(dir: &Path, file: &ManifestFile) -> PathBuf {
    dir.join(STAMP_DIR)
        .join(format!("{}.verified.json", file.path.replace('/', "__")))
}

fn verify_in(manifest: &ModelManifest, dir: &Path, force: bool) -> Result<(), DictationError> {
    if manifest.is_placeholder() {
        return Err(DictationError::ModelDownloadFailed(
            "The Pianissimo model manifest has not been published yet".into(),
        ));
    }
    if dir.is_dir() {
        // Best effort: without the directory stamps are simply not persisted.
        let _ = std::fs::create_dir_all(dir.join(STAMP_DIR));
    }
    for file in manifest.files {
        let path = dir.join(file.path);
        verify_file_with_stamp(&path, &stamp_path_for(dir, file), file.integrity(), force)?;
    }
    Ok(())
}

/// Verify the installed model against the manifest. Files with a matching
/// persistent stamp are not re-hashed. With the dev override active only
/// presence of the required items is checked.
pub fn verify_downloaded(model: PianissimoModel) -> Result<(), DictationError> {
    verify_installed(model, false)
}

/// Like [`verify_downloaded`] but ignores every stamp and re-hashes all files
/// (`sagascript engine doctor --verify-model`).
pub fn verify_downloaded_forced(model: PianissimoModel) -> Result<(), DictationError> {
    verify_installed(model, true)
}

fn verify_installed(model: PianissimoModel, force: bool) -> Result<(), DictationError> {
    let manifest = active(model);
    if let Some(dir) = override_dir(model) {
        return if override_is_usable(manifest, &dir) {
            Ok(())
        } else {
            Err(DictationError::ModelDownloadFailed(format!(
                "{}={} must contain {}",
                model_dir_env(model),
                dir.display(),
                manifest.required_items.join(", ")
            )))
        };
    }
    let models = models_dir();
    recover_in(manifest, &models);
    verify_in(manifest, &installed_dir_in(manifest, &models), force)
}

// ---- install --------------------------------------------------------------

fn install_err(message: impl Into<String>) -> DictationError {
    DictationError::ModelDownloadFailed(message.into())
}

/// True when any part of an entry name is a filesystem root or a drive: a
/// leading `/` or `\`, or any `/`- or `\`-separated part that starts with a
/// drive letter and a colon (`C:\x`, `C:x`, `wrapper/C:/x`).
///
/// zip 9's `enclosed_name` drops a root or drive at the start of a name and
/// returns the rest as a relative path (zip 4 returned `None`), and keeps a
/// `C:` part further in as an ordinary component. `PathBuf::push` of such a
/// part replaces everything pushed before it on a Windows host, so
/// `wrapper/C:/x` would come out as `C:x`, outside the extraction directory.
/// A model archive has no reason to carry any of these, so refuse the archive.
/// Windows syntax is checked on every host, as zip 9 parses entry names that way.
fn has_root_or_drive(name: &str) -> bool {
    name.starts_with(['/', '\\'])
        || name.split(['/', '\\']).any(|part| {
            let bytes = part.as_bytes();
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        })
}

/// `dest` joined with `relative`, or `None` unless the result is a plain
/// descendant of `dest`: every component of `relative` is a normal name (no
/// `..`, root or drive prefix) and the joined path is still under `dest`.
///
/// A second line of defence behind `enclosed_name` and [`has_root_or_drive`]:
/// `Path::join` of a rooted or drive-prefixed path replaces the base, so this
/// checks the path that is actually written.
fn resolve_inside(dest: &Path, relative: &Path) -> Option<PathBuf> {
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let target = dest.join(relative);
    target.starts_with(dest).then_some(target)
}

/// How many characters of an entry name an error message shows.
const SHOWN_ENTRY_NAME_CHARS: usize = 200;

/// An entry name for an error message. A zip name may be 64 KiB, and the
/// message reaches logs and the UI; the caller formats the result with `{:?}`,
/// which escapes control characters.
fn shown_entry_name(name: &str) -> String {
    let mut shown: String = name.chars().take(SHOWN_ENTRY_NAME_CHARS).collect();
    if name.chars().nth(SHOWN_ENTRY_NAME_CHARS).is_some() {
        shown.push('…');
    }
    shown
}

/// Extract `archive` with path-traversal, symlink and size guards.
fn extract_archive(archive: &Path, dest: &Path, max_bytes: u64) -> Result<(), DictationError> {
    let file = std::fs::File::open(archive)
        .map_err(|e| install_err(format!("Cannot open model archive: {e}")))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| install_err(format!("Model archive is not a valid zip file: {e}")))?;
    let mut written_total: u64 = 0;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|e| install_err(format!("Corrupt model archive entry {index}: {e}")))?;
        // `entry.name()` is fallible in zip 9; the raw bytes, decoded lossily,
        // serve the root/drive check and the (capped) messages.
        let name = String::from_utf8_lossy(entry.name_raw()).into_owned();
        let shown = shown_entry_name(&name);
        let escapes = || {
            install_err(format!(
                "Model archive entry {shown:?} escapes the extraction directory"
            ))
        };
        let relative = entry
            .enclosed_name()
            .filter(|_| !has_root_or_drive(&name))
            .ok_or_else(escapes)?;
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(install_err(format!(
                "Model archive entry {shown:?} is a symlink, which is not allowed"
            )));
        }
        let target = resolve_inside(dest, &relative).ok_or_else(escapes)?;
        if entry.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| install_err(format!("Cannot create {}: {e}", target.display())))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| install_err(format!("Cannot create {}: {e}", parent.display())))?;
        }
        let mut out = std::fs::File::create(&target)
            .map_err(|e| install_err(format!("Cannot create {}: {e}", target.display())))?;
        // Bounded copy: a lying header cannot exceed the manifest's total size.
        let remaining = max_bytes.saturating_sub(written_total);
        let copied = std::io::copy(
            &mut std::io::Read::take(&mut entry, remaining + 1),
            &mut out,
        )
        .map_err(|e| install_err(format!("Cannot extract {}: {e}", target.display())))?;
        written_total += copied;
        if written_total > max_bytes {
            return Err(install_err(
                "Model archive expands beyond the size declared in the manifest",
            ));
        }
    }
    Ok(())
}

/// The archive may wrap everything in one top-level directory; return the
/// directory that holds the manifest files.
fn content_root(extracted: &Path, manifest: &ModelManifest) -> PathBuf {
    let has_first = |dir: &Path| {
        manifest
            .files
            .first()
            .is_some_and(|file| dir.join(file.path).exists())
    };
    if has_first(extracted) {
        return extracted.to_path_buf();
    }
    if let Ok(mut entries) = std::fs::read_dir(extracted) {
        if let (Some(Ok(only)), None) = (entries.next(), entries.next()) {
            if only.path().is_dir() && has_first(&only.path()) {
                return only.path();
            }
        }
    }
    extracted.to_path_buf()
}

/// Suffix marker for a previous install moved aside during promotion.
const PREVIOUS_MARKER: &str = ".previous-";
const STAGING_PREFIX: &str = ".pianissimo-extract-";
const LEGACY_TRASH_PREFIX: &str = ".pianissimo-old-";
/// Staging directories younger than this may belong to a concurrent install
/// in another process (app + CLI) and are left alone.
const STALE_STAGING_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Another model's staging directory is only abandoned past this age: a
/// download's directory keeps its creation time while files fill it, and a
/// slow download of a large file can outlast [`STALE_STAGING_AGE`].
const OTHER_MODEL_STAGING_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Every artifact's model id: staging directories are named after them.
const ALL_MODEL_IDS: [&str; 6] = [
    MODEL_ID,
    ONNX_MODEL_ID,
    DA_MODEL_ID,
    DA_ONNX_MODEL_ID,
    NO_MODEL_ID,
    NO_ONNX_MODEL_ID,
];

/// A fresh staging directory for `manifest`'s install:
/// `.pianissimo-extract-<model id>-<uuid>`.
fn staging_dir_in(manifest: &ModelManifest, models: &Path) -> PathBuf {
    models.join(format!(
        "{STAGING_PREFIX}{}-{}",
        manifest.model_id,
        uuid::Uuid::new_v4()
    ))
}

/// Whose leftover a directory in the models folder is, seen from `manifest`.
#[derive(Debug, PartialEq, Eq)]
enum Staging {
    /// A staging directory of this model.
    Own,
    /// A staging directory of another model: possibly a download in progress
    /// right now (a large file can take well over an hour), so only removed
    /// past [`OTHER_MODEL_STAGING_AGE`].
    Other,
    /// From a release that did not name staging directories after the model,
    /// or the legacy trash prefix.
    Unowned,
}

fn staging_kind(name: &str, manifest: &ModelManifest) -> Option<Staging> {
    if name.starts_with(LEGACY_TRASH_PREFIX) {
        return Some(Staging::Unowned);
    }
    let rest = name.strip_prefix(STAGING_PREFIX)?;
    let named = |id: &str| rest.starts_with(&format!("{id}-"));
    Some(if named(manifest.model_id) {
        Staging::Own
    } else if ALL_MODEL_IDS.iter().any(|id| named(id)) {
        Staging::Other
    } else {
        Staging::Unowned
    })
}

/// Move the verified `root` into `final_dir`, keeping any previous install as
/// `<final>.previous-<uuid>` until the new one is in place.
///
/// Crash consistency: a directory rename is atomic, but two renames are not.
/// The states a crash can leave are: (a) old install at `final`, nothing
/// else (before step 1); (b) old install only at the backup name, `final`
/// missing (between the renames); (c) new install at `final` with a leftover
/// backup (after step 2). [`recover_in`] runs on every entry point: in (b) it
/// renames a verifying backup back to `final`, in (c) it deletes the backup
/// once `final` verifies. So an active install is never lost, only briefly
/// absent until the next check.
fn promote_in(root: &Path, final_dir: &Path) -> Result<(), DictationError> {
    let backup = final_dir.file_name().map(|name| {
        final_dir.with_file_name(format!(
            "{}{PREVIOUS_MARKER}{}",
            name.to_string_lossy(),
            uuid::Uuid::new_v4()
        ))
    });
    let backup = match backup {
        Some(backup) if final_dir.exists() => {
            std::fs::rename(final_dir, &backup)
                .map_err(|e| install_err(format!("Cannot replace existing model: {e}")))?;
            Some(backup)
        }
        _ => None,
    };
    if let Err(e) = std::fs::rename(root, final_dir) {
        if let Some(backup) = &backup {
            let _ = std::fs::rename(backup, final_dir);
        }
        return Err(install_err(format!("Cannot move model into place: {e}")));
    }
    if let Some(backup) = backup {
        let _ = std::fs::remove_dir_all(backup);
    }
    Ok(())
}

fn previous_backups(manifest: &ModelManifest, models: &Path) -> Vec<PathBuf> {
    let prefix = format!("{}{PREVIOUS_MARKER}", manifest.versioned_id());
    let Ok(entries) = std::fs::read_dir(models) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix) && e.path().is_dir())
        .map(|e| e.path())
        .collect()
}

/// Cheap recovery from an interrupted promotion: restore a verifying backup
/// when the final directory is missing; delete backups once the final install
/// verifies. Never removes the only usable copy.
fn recover_in(manifest: &ModelManifest, models: &Path) {
    if manifest.is_placeholder() {
        return;
    }
    let backups = previous_backups(manifest, models);
    if backups.is_empty() {
        return;
    }
    let final_dir = installed_dir_in(manifest, models);
    if final_dir.exists() {
        if is_downloaded_in(manifest, &final_dir) && verify_in(manifest, &final_dir, false).is_ok()
        {
            for backup in backups {
                let _ = std::fs::remove_dir_all(backup);
            }
        }
        return;
    }
    for backup in backups {
        if is_downloaded_in(manifest, &backup) && verify_in(manifest, &backup, false).is_ok() {
            match std::fs::rename(&backup, &final_dir) {
                Ok(()) => {
                    warn!(
                        "Restored previous Pianissimo install from {}",
                        backup.display()
                    );
                    return;
                }
                Err(error) => warn!("Cannot restore {}: {error}", backup.display()),
            }
        }
    }
}

/// Remove abandoned staging directories not modified within `min_age`: of
/// `manifest`'s model and unowned ones (`.pianissimo-extract-*` of older
/// releases, legacy `.pianissimo-old-*`); another model's only past
/// [`OTHER_MODEL_STAGING_AGE`]. Backups and the active install are never
/// touched here.
fn remove_stale_staging(manifest: &ModelManifest, models: &Path, min_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(models) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let min_age = match staging_kind(&name, manifest) {
            Some(Staging::Own | Staging::Unowned) => min_age,
            Some(Staging::Other) => min_age.max(OTHER_MODEL_STAGING_AGE),
            None => continue,
        };
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default();
        if age >= min_age {
            if let Err(error) = remove_dir_if_present(&entry.path()) {
                warn!("{error}");
            }
        }
    }
}

/// Bytes required to download and install: archive (archive sources only) +
/// installed size + 10%.
fn required_space(manifest: &ModelManifest) -> u64 {
    let archive = match manifest.source {
        ModelSource::Archive { archive, .. } => archive.size,
        ModelSource::Files { .. } => 0,
    };
    let base = archive.saturating_add(manifest.installed_size());
    base.saturating_add(base / 10)
}

fn ensure_free_space(needed: u64, available: Option<u64>) -> Result<(), DictationError> {
    match available {
        Some(free) if free < needed => {
            const GB: f64 = 1_000_000_000.0;
            Err(install_err(format!(
                "Not enough free disk space for the Pianissimo model: need {:.1} GB, {:.1} GB available",
                needed as f64 / GB,
                free as f64 / GB
            )))
        }
        _ => Ok(()),
    }
}

/// Free bytes on the filesystem holding `dir`; `None` when unknown.
fn free_space_bytes(dir: &Path) -> Option<u64> {
    fs2::available_space(dir).ok()
}

/// Extract `archive`, verify every manifest file, and atomically move the result
/// to its final directory under `models`. The archive itself must already have
/// been verified by the caller. Returns the installed directory.
pub(crate) fn install_archive_in(
    manifest: &ModelManifest,
    archive: &Path,
    models: &Path,
) -> Result<PathBuf, DictationError> {
    std::fs::create_dir_all(models)
        .map_err(|e| install_err(format!("Failed to create models directory: {e}")))?;
    let staging = staging_dir_in(manifest, models);
    let result = (|| {
        std::fs::create_dir(&staging)
            .map_err(|e| install_err(format!("Cannot create staging directory: {e}")))?;
        extract_archive(
            archive,
            &staging,
            manifest.installed_size().saturating_add(1 << 20),
        )?;
        let root = content_root(&staging, manifest);
        verify_in(manifest, &root, true)?;
        write_attribution(manifest, &root)?;
        let final_dir = installed_dir_in(manifest, models);
        promote_in(&root, &final_dir)?;
        Ok(final_dir)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Write the licence/attribution notice into an installed directory whose
/// artifact does not ship one itself (the ONNX file set).
fn write_attribution(manifest: &ModelManifest, dir: &Path) -> Result<(), DictationError> {
    if manifest.files.iter().any(|f| f.path == ATTRIBUTION_FILE) {
        return Ok(());
    }
    std::fs::write(
        dir.join(ATTRIBUTION_FILE),
        format!("{}\n", manifest.attribution),
    )
    .map_err(|e| install_err(format!("Cannot write attribution notice: {e}")))
}

/// Verify a staging directory of individually downloaded files and install it.
pub(crate) fn install_staged_files_in(
    manifest: &ModelManifest,
    staging: &Path,
    models: &Path,
) -> Result<PathBuf, DictationError> {
    verify_in(manifest, staging, true)?;
    write_attribution(manifest, staging)?;
    let final_dir = installed_dir_in(manifest, models);
    promote_in(staging, &final_dir)?;
    Ok(final_dir)
}

/// Download every file of a file-list manifest into a fresh staging directory,
/// then verify and install it. `fetch(url, dest, integrity, progress)` downloads
/// one file (injectable for tests); progress is aggregated across files. The
/// directory work and the verification (a full hash of every file) run on the
/// blocking pool.
async fn download_files_in<F, Fut>(
    manifest: &ModelManifest,
    models: &Path,
    progress_callback: impl Fn(u64, u64) + Send + 'static,
    fetch: F,
) -> Result<PathBuf, DictationError>
where
    F: Fn(String, PathBuf, DownloadIntegrity, Box<dyn Fn(u64, u64) + Send>) -> Fut,
    Fut: std::future::Future<Output = Result<(), DictationError>>,
{
    let manifest = *manifest;
    let models = models.to_path_buf();
    let staging = staging_dir_in(&manifest, &models);
    run_blocking({
        let models = models.clone();
        move || {
            std::fs::create_dir_all(&models)
                .map_err(|e| install_err(format!("Failed to create models directory: {e}")))
        }
    })
    .await?;
    let total = manifest.download_size();
    let progress = std::sync::Arc::new(std::sync::Mutex::new(progress_callback));
    let result = async {
        run_blocking({
            let staging = staging.clone();
            move || {
                std::fs::create_dir(&staging)
                    .map_err(|e| install_err(format!("Cannot create staging directory: {e}")))
            }
        })
        .await?;
        let mut done: u64 = 0;
        for file in manifest.files {
            let url = manifest
                .file_url(file)
                .ok_or_else(|| install_err("Model manifest has no per-file download URLs"))?;
            info!("Downloading Pianissimo model file {url}");
            let dest = staging.join(file.path);
            let base = done;
            let progress = std::sync::Arc::clone(&progress);
            fetch(
                url,
                dest.clone(),
                file.integrity(),
                Box::new(move |downloaded, _| {
                    if let Ok(callback) = progress.lock() {
                        callback(base + downloaded, total);
                    }
                }),
            )
            .await?;
            done += file.size;
        }
        let (staging, models) = (staging.clone(), models.clone());
        run_blocking(move || {
            for file in manifest.files {
                // The download helper leaves a verification stamp beside each file.
                crate::download::remove_verification_stamp(&staging.join(file.path));
            }
            install_staged_files_in(&manifest, &staging, &models)
        })
        .await
    }
    .await;
    let _ = run_blocking(move || {
        let _ = std::fs::remove_dir_all(&staging);
        Ok(())
    })
    .await;
    result
}

/// Download `model` for this platform (Core ML archive or files, or the ONNX
/// files), verify and install it. Removes the archive and any legacy NeMo/GGUF
/// files afterwards.
pub async fn download(
    model: PianissimoModel,
    progress_callback: impl Fn(u64, u64) + Send + 'static,
) -> Result<PathBuf, DictationError> {
    let manifest = active(model);
    let env = model_dir_env(model);
    if let Some(dir) = override_dir(model) {
        info!("Using {env}={}; nothing to download", dir.display());
        let usable = run_blocking({
            let dir = dir.clone();
            move || Ok(override_is_usable(manifest, &dir))
        })
        .await?;
        return if usable {
            Ok(dir)
        } else {
            Err(install_err(format!(
                "{env}={} must contain {}",
                dir.display(),
                manifest.required_items.join(", ")
            )))
        };
    }
    let models = run_blocking(|| Ok(models_dir())).await?;
    download_in(manifest, &models, free_space_bytes, progress_callback).await
}

/// What [`prepare_download`] found.
enum Preparation {
    /// A verified install is already in place.
    Installed(PathBuf),
    /// Nothing usable is installed and there is room for a download.
    Download,
}

/// The blocking part of [`download_in`] before any network access: create the
/// models directory, recover an interrupted promotion, accept a verified
/// existing install (hashing files that have no stamp), and check free space.
fn prepare_download(
    manifest: &ModelManifest,
    models: &Path,
    free_space: impl Fn(&Path) -> Option<u64>,
) -> Result<Preparation, DictationError> {
    std::fs::create_dir_all(models)
        .map_err(|e| install_err(format!("Failed to create models directory: {e}")))?;
    recover_in(manifest, models);
    let destination = installed_dir_in(manifest, models);

    if is_downloaded_in(manifest, &destination) && verify_in(manifest, &destination, false).is_ok()
    {
        info!(
            "Pianissimo model already exists at {}",
            destination.display()
        );
        cleanup_superseded(manifest, models);
        return Ok(Preparation::Installed(destination));
    }
    if manifest.is_placeholder() {
        return Err(install_err(
            "The Pianissimo model has not been published yet (manifest placeholder)",
        ));
    }
    remove_stale_staging(manifest, models, STALE_STAGING_AGE);
    ensure_free_space(required_space(manifest), free_space(models))?;
    Ok(Preparation::Download)
}

async fn download_in(
    manifest: &'static ModelManifest,
    models: &Path,
    free_space: impl Fn(&Path) -> Option<u64> + Send + 'static,
    progress_callback: impl Fn(u64, u64) + Send + 'static,
) -> Result<PathBuf, DictationError> {
    let models = models.to_path_buf();
    let preparation = run_blocking({
        let models = models.clone();
        move || prepare_download(manifest, &models, free_space)
    })
    .await?;
    if let Preparation::Installed(destination) = preparation {
        return Ok(destination);
    }

    let installed = match manifest.source {
        ModelSource::Files { .. } => {
            download_files_in(
                manifest,
                &models,
                progress_callback,
                |url, dest, integrity, progress| async move {
                    download_to_path(&url, &dest, "part", integrity, None, progress).await
                },
            )
            .await?
        }
        ModelSource::Archive {
            url,
            archive: integrity,
        } => {
            let archive = models.join(format!("{}.zip", manifest.versioned_id()));
            if prepare_existing_artifact_async(&archive, integrity).await?
                != ExistingArtifact::Verified
            {
                info!("Downloading Pianissimo model from {url}");
                download_to_path(
                    url,
                    &archive,
                    "zip",
                    integrity,
                    Some(b"PK\x03\x04"),
                    progress_callback,
                )
                .await?;
            }
            let installed = tokio::task::spawn_blocking({
                let models = models.clone();
                move || {
                    let installed = install_archive_in(manifest, &archive, &models);
                    crate::download::remove_verification_stamp(&archive);
                    let _ = std::fs::remove_file(&archive);
                    installed
                }
            })
            .await
            .map_err(|e| install_err(format!("Model install task failed: {e}")))?;
            installed?
        }
    };

    // Best effort: the install itself already succeeded.
    if let Err(error) = run_blocking({
        let models = models.clone();
        move || {
            cleanup_superseded(manifest, &models);
            Ok(())
        }
    })
    .await
    {
        warn!("Could not clean up superseded Pianissimo files: {error}");
    }
    info!(
        "Pianissimo model installed: {}",
        scrub_paths(&installed.display().to_string())
    );
    Ok(installed)
}

// ---- cleanup --------------------------------------------------------------

fn remove_file_if_present(path: &Path) -> Result<(), DictationError> {
    crate::download::remove_verification_stamp(path);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(install_err(format!(
            "Failed to delete Pianissimo model file at {}: {error}",
            path.display()
        ))),
    }
}

fn remove_dir_if_present(path: &Path) -> Result<(), DictationError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(install_err(format!(
            "Failed to delete Pianissimo model at {}: {error}",
            path.display()
        ))),
    }
}

/// Remove the NeMo-era GGUF (and the original `.nemo` checkpoint) plus stamps.
pub(crate) fn remove_legacy_files_in(models: &Path) -> Result<(), DictationError> {
    remove_file_if_present(&models.join(LEGACY_GGUF_FILENAME))?;
    remove_file_if_present(&models.join(LEGACY_NEMO_FILENAME))
}

/// Whether `manifest` is a Swedish artifact: only those replaced the NeMo-era
/// legacy files.
fn is_swedish(manifest: &ModelManifest) -> bool {
    [MODEL_ID, ONNX_MODEL_ID].contains(&manifest.model_id)
}

/// Best-effort cleanup after a successful install: legacy files (Swedish),
/// older revisions of this model, and leftover staging directories.
fn cleanup_superseded(manifest: &ModelManifest, models: &Path) {
    if is_swedish(manifest) {
        if let Err(error) = remove_legacy_files_in(models) {
            warn!("Could not remove legacy Pianissimo files: {error}");
        }
    }
    let current = manifest.versioned_id();
    let prefix = format!("{}-", manifest.model_id);
    let Ok(entries) = std::fs::read_dir(models) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale_revision = name.starts_with(&prefix)
            && name != current
            && !name.contains(PREVIOUS_MARKER)
            && entry.path().is_dir();
        if stale_revision {
            if let Err(error) = remove_dir_if_present(&entry.path()) {
                warn!("{error}");
            }
        }
    }
    // Fresh staging directories may be another process's download in progress
    // (of this model or another), so only abandoned ones go.
    remove_stale_staging(manifest, models, STALE_STAGING_AGE);
}

fn delete_in(manifest: &ModelManifest, models: &Path) -> Result<(), DictationError> {
    remove_dir_if_present(&installed_dir_in(manifest, models))?;
    remove_file_if_present(&models.join(format!("{}.zip", manifest.versioned_id())))?;
    if is_swedish(manifest) {
        remove_legacy_files_in(models)?;
    }
    Ok(())
}

/// Remove the installed `model`, any partial archive, and (Swedish) the legacy
/// GGUF on explicit user-initiated deletion. A dev override directory is never
/// touched.
pub fn delete(model: PianissimoModel) -> Result<(), DictationError> {
    // A running host may hold the model open; stop it before removing files.
    crate::transcription::pianissimo_backend::shutdown_shared_client();
    let models = models_dir();
    if is_overridden(model) {
        warn!(
            "{} is set; leaving the override directory untouched",
            model_dir_env(model)
        );
    }
    delete_in(active(model), &models)?;
    cleanup_superseded(active(model), &models);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use sagascript_testsupport::sha256_hex;

    use super::*;

    /// Fixture files: (relative path, contents).
    const FIXTURE: [(&str, &[u8]); 6] = [
        ("Preprocessor.mlpackage/Manifest.json", b"{\"pre\":1}"),
        (
            "Encoder.mlpackage/Data/com.apple.CoreML/weights/weight.bin",
            b"encoder-weights",
        ),
        ("Decoder.mlpackage/Manifest.json", b"{\"dec\":1}"),
        ("JointDecisionv3.mlpackage/Manifest.json", b"{\"joint\":1}"),
        ("parakeet_vocab.json", b"[\"a\"]"),
        ("LICENSE-and-attribution.txt", b"CC BY 4.0"),
    ];

    fn leak(value: String) -> &'static str {
        Box::leak(value.into_boxed_str())
    }

    fn build_zip(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join("model.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    /// Like [`build_zip`], but each entry carries a full Unix `st_mode` (file
    /// type and permission bits) as its external attributes; 0 leaves it unset.
    fn build_zip_with_modes(dir: &Path, entries: &[(&str, &[u8], u32)]) -> PathBuf {
        let path = dir.join("model.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (name, bytes, mode) in entries {
            let mut options = zip::write::SimpleFileOptions::default();
            if *mode != 0 {
                // The writer records the host's system (DOS on Windows), and a
                // DOS entry's attributes carry no Unix mode; archives made on
                // macOS are Unix.
                options = options
                    .system(zip::System::Unix)
                    .external_attributes(mode << 16);
            }
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    /// Every path below `root`, `/`-separated and sorted, to compare the tree
    /// before and after a rejected install.
    fn tree(root: &Path) -> Vec<String> {
        fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                out.push(name.clone());
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), &format!("{name}/"), out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, "", &mut out);
        out.sort();
        out
    }

    fn manifest_for(entries: &[(&str, &[u8])], archive: &Path) -> ModelManifest {
        let files: Vec<ManifestFile> = entries
            .iter()
            .map(|(path, bytes)| ManifestFile {
                path: leak((*path).to_string()),
                size: bytes.len() as u64,
                sha256: leak(sha256_hex(bytes)),
            })
            .collect();
        let bytes = fs::read(archive).unwrap();
        ModelManifest {
            model_id: "pianissimo-sv-coreml",
            revision: "test1",
            source: ModelSource::Archive {
                url: "http://invalid.example/model.zip",
                archive: DownloadIntegrity {
                    sha256: leak(sha256_hex(&bytes)),
                    size: bytes.len() as u64,
                },
            },
            files: Box::leak(files.into_boxed_slice()),
            required_items: &REQUIRED_ITEMS,
            attribution: ATTRIBUTION,
        }
    }

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn production_manifest_is_published_pinned_and_complete() {
        assert_eq!(
            MANIFEST.versioned_id(),
            format!("pianissimo-sv-coreml-{}", MANIFEST.revision)
        );
        assert!(
            !MANIFEST.is_placeholder(),
            "production manifest must reference the published artifact"
        );
        let ModelSource::Archive { url, archive } = MANIFEST.source else {
            panic!("Core ML manifest must be an archive");
        };
        let pinned = regex_lite_commit(url);
        assert!(
            pinned,
            "model URL must be pinned to a 40-hex Hugging Face commit: {url}"
        );
        assert!(!url.contains("/resolve/main/"));
        assert!(url.ends_with(".zip"));
        let hex64 = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        assert!(hex64(archive.sha256));
        assert!(archive.size > MANIFEST.installed_size());
        for file in MANIFEST.files {
            assert!(hex64(file.sha256), "{} has no real digest", file.path);
            assert!(file.size > 0, "{} has no size", file.path);
        }
        for required in REQUIRED_ITEMS {
            assert!(
                MANIFEST
                    .files
                    .iter()
                    .any(|f| f.path.starts_with(required) || f.path == required),
                "{required} missing from manifest"
            );
        }
        for extra in ["manifest.json", "LICENSE-and-attribution.txt"] {
            assert!(MANIFEST.files.iter().any(|f| f.path == extra));
        }
    }

    /// `https://huggingface.co/<owner>/<repo>/resolve/<40-hex commit>/<file>`.
    fn regex_lite_commit(url: &str) -> bool {
        let Some(rest) = url.strip_prefix("https://huggingface.co/") else {
            return false;
        };
        let parts: Vec<&str> = rest.split('/').collect();
        parts.len() == 5
            && parts[2] == "resolve"
            && parts[3].len() == 40
            && parts[3].bytes().all(|b| b.is_ascii_hexdigit())
    }

    #[test]
    fn install_extracts_verifies_and_renames_atomically() {
        let root = tmp();
        let models = root.path().join("Models");
        fs::create_dir_all(&models).unwrap();
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);

        let dir = install_archive_in(&manifest, &archive, &models).unwrap();

        assert_eq!(dir, models.join("pianissimo-sv-coreml-test1"));
        assert!(is_downloaded_in(&manifest, &dir));
        verify_in(&manifest, &dir, false).unwrap();
        // Stamps live outside the mlpackages.
        assert!(dir.join(STAMP_DIR).is_dir());
        assert!(!dir
            .join("Encoder.mlpackage")
            .join("Data")
            .join("com.apple.CoreML")
            .join("weights")
            .join("weight.bin.verified.json")
            .exists());
        // No staging leftovers.
        let leftovers: Vec<_> = fs::read_dir(&models)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn install_accepts_single_top_level_directory_in_archive() {
        let root = tmp();
        let models = root.path().join("Models");
        let wrapped: Vec<(String, &[u8])> = FIXTURE
            .iter()
            .map(|(p, b)| (format!("wrapper/{p}"), *b))
            .collect();
        let refs: Vec<(&str, &[u8])> = wrapped.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let archive = build_zip(root.path(), &refs);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = install_archive_in(&manifest, &archive, &models).unwrap();
        assert!(is_downloaded_in(&manifest, &dir));
    }

    #[test]
    fn corrupt_file_in_archive_leaves_no_install() {
        let root = tmp();
        let models = root.path().join("Models");
        fs::create_dir_all(&models).unwrap();
        let good = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &good);
        // Same sizes, different bytes in one file.
        let mut bad_entries = FIXTURE.to_vec();
        bad_entries[1] = (FIXTURE[1].0, b"ENCODER-WEIGHTS");
        let bad = build_zip(root.path(), &bad_entries);

        let error = install_archive_in(&manifest, &bad, &models).unwrap_err();

        assert!(error.to_string().contains("integrity"), "{error}");
        assert!(!installed_dir_in(&manifest, &models).exists());
        assert_eq!(
            fs::read_dir(&models).unwrap().count(),
            0,
            "staging dir cleaned up"
        );
    }

    #[test]
    fn truncated_or_garbage_archive_is_rejected_without_touching_existing_install() {
        let root = tmp();
        let models = root.path().join("Models");
        fs::create_dir_all(&models).unwrap();
        let good = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &good);
        let dir = install_archive_in(&manifest, &good, &models).unwrap();

        let garbage = root.path().join("garbage.zip");
        fs::write(&garbage, b"PK\x03\x04 definitely not a zip").unwrap();
        let error = install_archive_in(&manifest, &garbage, &models).unwrap_err();

        assert!(error.to_string().contains("zip"), "{error}");
        assert!(is_downloaded_in(&manifest, &dir), "previous install intact");
    }

    #[test]
    fn missing_manifest_file_in_archive_is_rejected() {
        let root = tmp();
        let models = root.path().join("Models");
        let good = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &good);
        let partial = build_zip(root.path(), &FIXTURE[..4]);
        assert!(install_archive_in(&manifest, &partial, &models).is_err());
        assert!(!installed_dir_in(&manifest, &models).exists());
    }

    #[test]
    fn path_traversal_entries_are_rejected() {
        let root = tmp();
        let models = root.path().join("Models");
        let mut entries = FIXTURE.to_vec();
        entries.push(("../escape.txt", b"x"));
        let archive = build_zip(root.path(), &entries);
        let manifest = manifest_for(&FIXTURE, &archive);
        let error = install_archive_in(&manifest, &archive, &models).unwrap_err();
        assert!(error.to_string().contains("escapes"), "{error}");
        assert!(!root.path().join("escape.txt").exists());
    }

    #[test]
    fn hostile_entry_names_are_rejected_and_nothing_is_written_outside_staging() {
        // Parent traversal, traversal that only escapes after descending, a
        // Windows-style separator, rooted and drive-letter names, and an
        // absolute path into the test root.
        for case in [
            "../escape.txt",
            "wrapper/../../escape.txt",
            "..\\escape.txt",
            "/escape.txt",
            "C:\\escape.txt",
            // A drive-letter component after the first: on a Windows host
            // `PathBuf::push("C:")` replaces everything pushed before it.
            "wrapper/C:/escape.txt",
            "a\\b\\D:\\x",
            "<absolute>",
        ] {
            let root = tmp();
            let models = root.path().join("Models");
            let name = if case == "<absolute>" {
                root.path()
                    .join("absolute-escape.txt")
                    .to_string_lossy()
                    .into_owned()
            } else {
                case.to_string()
            };
            let mut entries = FIXTURE.to_vec();
            entries.push((name.as_str(), b"x"));
            let archive = build_zip(root.path(), &entries);
            let manifest = manifest_for(&FIXTURE, &archive);

            let error = install_archive_in(&manifest, &archive, &models)
                .expect_err(&format!("{name} must be rejected"));

            assert!(error.to_string().contains("escapes"), "{name}: {error}");
            // Only the archive and the empty models directory remain: no
            // escaped file anywhere, no staging leftovers, no install.
            assert_eq!(tree(root.path()), ["Models", "model.zip"], "{name}");
        }
    }

    #[test]
    fn entry_names_in_errors_are_capped_and_escaped() {
        let root = tmp();
        let models = root.path().join("Models");
        let rejection = |name: &str| {
            let mut entries = FIXTURE.to_vec();
            entries.push((name, b"x"));
            let archive = build_zip(root.path(), &entries);
            let manifest = manifest_for(&FIXTURE, &archive);
            install_archive_in(&manifest, &archive, &models)
                .expect_err("hostile name must be rejected")
                .to_string()
        };

        // A zip name may be 64 KiB; only its start is echoed, cut on a char
        // boundary and marked as cut.
        let long = rejection(&format!("../{}", "é".repeat(5_000)));
        assert!(long.contains("escapes"), "{long}");
        assert!(long.contains("ééé…\""), "{long}");
        assert!(long.chars().count() < 400, "{} chars", long.chars().count());

        // A short name is echoed whole, without the marker.
        let short = rejection("../short.txt");
        assert!(short.contains("\"../short.txt\""), "{short}");
        assert!(!short.contains('…'), "{short}");

        // Escapes still apply: no raw control character reaches the message.
        let control = rejection("../\u{1b}[31mred\nline");
        assert!(!control.chars().any(char::is_control), "{control:?}");
    }

    #[test]
    fn extraction_targets_must_stay_under_the_destination() {
        // No archive entry reaches this check once `enclosed_name` and
        // `has_root_or_drive` have run: they never let these paths through, on
        // any host. So the check is tested directly.
        let root = tmp();
        let dest = root.path().join("staging");

        assert_eq!(
            resolve_inside(&dest, Path::new("a/b.txt")),
            Some(dest.join("a").join("b.txt"))
        );
        // `dest/../escape.txt` still starts with `dest` lexically; only the
        // component check catches it.
        assert_eq!(resolve_inside(&dest, Path::new("../escape.txt")), None);
        assert_eq!(resolve_inside(&dest, Path::new("a/../../escape.txt")), None);
        // A rooted path makes `join` replace the base.
        assert_eq!(
            resolve_inside(&dest, &root.path().join("elsewhere.txt")),
            None
        );
        // So does a drive-prefixed one, where drives exist.
        #[cfg(windows)]
        assert_eq!(resolve_inside(&dest, Path::new("C:escape.txt")), None);
    }

    #[test]
    fn symlink_entries_are_rejected_and_nothing_is_created() {
        let root = tmp();
        let models = root.path().join("Models");
        // S_IFLNK | 0o777, the way `zip -y` and `ditto` store a symlink.
        let mut entries: Vec<(&str, &[u8], u32)> =
            FIXTURE.iter().map(|(p, b)| (*p, *b, 0)).collect();
        entries.push(("model-link", b"/etc/passwd", 0o120_777));
        let archive = build_zip_with_modes(root.path(), &entries);
        let manifest = manifest_for(&FIXTURE, &archive);

        let error = install_archive_in(&manifest, &archive, &models).unwrap_err();

        assert!(error.to_string().contains("symlink"), "{error}");
        assert_eq!(tree(root.path()), ["Models", "model.zip"]);
    }

    #[cfg(unix)]
    #[test]
    fn archive_unix_modes_are_ignored_on_extraction() {
        use std::os::unix::fs::PermissionsExt;

        let root = tmp();
        let models = root.path().join("Models");
        // setuid + setgid + sticky + rwxr-xr-x on a regular file (0o7755): none
        // of it may reach the extracted file. zip 9's `unix_mode()` already
        // clears the special bits (0o7000) of a Unix entry, so what this pins
        // today is that the execute bits are not applied either; the 0o7000
        // part of the mask only matters if a zip release stops clearing them
        // (the SUID/SGID class of RUSTSEC-2026-0367).
        let mut entries: Vec<(&str, &[u8], u32)> =
            FIXTURE.iter().map(|(p, b)| (*p, *b, 0)).collect();
        entries[4].2 = 0o107_755;
        let archive = build_zip_with_modes(root.path(), &entries);
        let manifest = manifest_for(&FIXTURE, &archive);

        let dir = install_archive_in(&manifest, &archive, &models).unwrap();

        let mode = fs::metadata(dir.join(FIXTURE[4].0))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7111, 0, "mode {mode:o}");
    }

    #[test]
    fn explicit_directory_entries_are_created_inside_the_install() {
        let root = tmp();
        let models = root.path().join("Models");
        let path = root.path().join("model.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer.add_directory("wrapper/", options).unwrap();
        writer.add_directory("wrapper/empty/", options).unwrap();
        for (name, bytes) in FIXTURE {
            writer
                .start_file(format!("wrapper/{name}"), options)
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        let manifest = manifest_for(&FIXTURE, &path);

        let dir = install_archive_in(&manifest, &path, &models).unwrap();

        assert!(is_downloaded_in(&manifest, &dir));
        assert!(dir.join("empty").is_dir());
    }

    #[test]
    fn reinstall_replaces_a_corrupt_previous_directory() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = install_archive_in(&manifest, &archive, &models).unwrap();
        fs::write(dir.join("parakeet_vocab.json"), b"[\"X\"]").unwrap(); // same size, wrong bytes
        assert!(verify_in(&manifest, &dir, false).is_err());

        let dir = install_archive_in(&manifest, &archive, &models).unwrap();

        verify_in(&manifest, &dir, false).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn second_verification_uses_stamps_and_forced_rehashes() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = install_archive_in(&manifest, &archive, &models).unwrap();
        let stamps: Vec<_> = fs::read_dir(dir.join(STAMP_DIR))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(stamps.len(), FIXTURE.len());
        verify_in(&manifest, &dir, false).unwrap();
        verify_in(&manifest, &dir, true).unwrap();
        // Forced verification catches a same-size in-place edit.
        fs::write(dir.join("parakeet_vocab.json"), b"[\"X\"]").unwrap();
        assert!(verify_in(&manifest, &dir, true).is_err());
    }

    #[test]
    fn delete_removes_install_archive_and_legacy_gguf() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = install_archive_in(&manifest, &archive, &models).unwrap();
        fs::write(models.join(LEGACY_GGUF_FILENAME), b"gguf").unwrap();
        fs::write(
            models.join(format!("{LEGACY_GGUF_FILENAME}.verified.json")),
            b"{}",
        )
        .unwrap();
        fs::write(models.join(LEGACY_NEMO_FILENAME), b"nemo").unwrap();

        delete_in(&manifest, &models).unwrap();
        delete_in(&manifest, &models).unwrap(); // idempotent

        assert!(!dir.exists());
        assert_eq!(fs::read_dir(&models).unwrap().count(), 0);
    }

    #[test]
    fn override_requires_all_items() {
        let root = tmp();
        assert!(!override_is_usable(&MANIFEST, root.path()));
        for item in REQUIRED_ITEMS {
            let path = root.path().join(item);
            if item.ends_with(".mlpackage") {
                fs::create_dir_all(path).unwrap();
            } else {
                fs::write(path, b"[]").unwrap();
            }
        }
        assert!(override_is_usable(&MANIFEST, root.path()));
    }

    #[test]
    fn empty_models_dir_is_never_reported_as_downloaded() {
        let root = tmp();
        assert!(!is_downloaded_in(&MANIFEST, root.path()));
        assert!(verify_in(&MANIFEST, root.path(), false).is_err());
    }

    // ---- file-list (ONNX) manifests -----------------------------------------

    const ONNX_FIXTURE: [(&str, &[u8]); 3] = [
        ("encoder-model.int8.onnx", b"encoder-bytes"),
        ("vocab.txt", b"<blk> 0\n"),
        ("config.json", b"{}"),
    ];

    fn files_manifest(entries: &[(&str, &[u8])]) -> ModelManifest {
        let files: Vec<ManifestFile> = entries
            .iter()
            .map(|(path, bytes)| ManifestFile {
                path: leak((*path).to_string()),
                size: bytes.len() as u64,
                sha256: leak(sha256_hex(bytes)),
            })
            .collect();
        let required: Vec<&'static str> = files.iter().map(|f| f.path).collect();
        ModelManifest {
            model_id: "pianissimo-sv-onnx",
            revision: "test1",
            source: ModelSource::Files {
                base_url: "http://invalid.example/repo",
            },
            files: Box::leak(files.into_boxed_slice()),
            required_items: Box::leak(required.into_boxed_slice()),
            attribution: ATTRIBUTION,
        }
    }

    /// Fake fetch: writes the fixture bytes for the URL's file name (optionally
    /// corrupted / failing) and reports progress.
    async fn run_download(
        manifest: &ModelManifest,
        models: &Path,
        corrupt: Option<&'static str>,
        fail: Option<&'static str>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) -> Result<PathBuf, DictationError> {
        download_files_in(
            manifest,
            models,
            move |d, t| seen.lock().unwrap().push((d, t)),
            move |url, dest, _integrity, progress| async move {
                let name = url.rsplit('/').next().unwrap().to_string();
                if fail == Some(name.as_str()) {
                    return Err(install_err("network down"));
                }
                let mut bytes = ONNX_FIXTURE
                    .iter()
                    .find(|(p, _)| *p == name)
                    .unwrap()
                    .1
                    .to_vec();
                if corrupt == Some(name.as_str()) {
                    bytes[0] ^= 0xff;
                }
                tokio::fs::write(&dest, &bytes).await.unwrap();
                progress(bytes.len() as u64, bytes.len() as u64);
                Ok(())
            },
        )
        .await
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn onnx_manifest_is_pinned_complete_and_sized() {
        let m = &ONNX_MANIFEST;
        assert_eq!(m.versioned_id(), "pianissimo-sv-onnx-32118e6");
        assert!(!m.is_placeholder());
        let ModelSource::Files { base_url } = m.source else {
            panic!("ONNX manifest must be a file list")
        };
        assert!(base_url.starts_with("https://huggingface.co/KlangAI/pianissimo-sv-onnx/resolve/"));
        assert!(regex_lite_commit(&format!("{base_url}/x")), "{base_url}");
        let hex64 = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        for file in m.files {
            assert!(hex64(file.sha256) && file.size > 0, "{}", file.path);
        }
        for required in ONNX_REQUIRED_ITEMS {
            assert!(m.files.iter().any(|f| f.path == required), "{required}");
        }
        assert_eq!(m.download_size(), m.installed_size());
        assert!((660_000_000..661_000_000).contains(&m.download_size()));
        assert_eq!(
            m.file_url(&m.files[0]).unwrap(),
            format!("{base_url}/config.json")
        );
        assert!(MANIFEST.file_url(&MANIFEST.files[0]).is_none());
        assert!(m.attribution.contains("CC BY 4.0") && m.attribution.contains("Klang AI AB"));
    }

    #[test]
    fn active_manifest_matches_the_platform() {
        if cfg!(target_os = "windows") {
            assert_eq!(active(PianissimoModel::Swedish).model_id, ONNX_MODEL_ID);
            assert_eq!(active(PianissimoModel::Danish).model_id, DA_ONNX_MODEL_ID);
        } else {
            assert_eq!(active(PianissimoModel::Swedish).model_id, MODEL_ID);
            assert_eq!(active(PianissimoModel::Danish).model_id, DA_MODEL_ID);
        }
    }

    #[test]
    fn danish_manifests_are_pinned_complete_and_distinct_from_swedish() {
        let hex40 = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let hex64 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        for (manifest, repo) in [
            (&DA_MANIFEST, "KlangAI/pianissimo-da-coreml"),
            (&DA_ONNX_MANIFEST, "KlangAI/pianissimo-da-onnx"),
        ] {
            let ModelSource::Files { base_url } = manifest.source else {
                panic!("{} must be a pinned file list", manifest.model_id);
            };
            let prefix = format!("https://huggingface.co/{repo}/resolve/");
            let commit = base_url.strip_prefix(&prefix).expect("pinned repository");
            assert!(hex40(commit), "{base_url} is not pinned to a commit");
            assert!(!manifest.is_placeholder());
            assert!(manifest.attribution.contains("KlangAI/pianissimo-da"));
            for file in manifest.files {
                assert!(hex64(file.sha256) && file.size > 0, "{}", file.path);
            }
            for item in manifest.required_items {
                assert!(
                    manifest.files.iter().any(
                        |file| file.path == *item || file.path.starts_with(&format!("{item}/"))
                    ),
                    "{item} is required but not downloaded"
                );
            }
            // Never shares an installed directory with a Swedish artifact.
            assert!(![MODEL_ID, ONNX_MODEL_ID].contains(&manifest.model_id));
            assert!(!is_swedish(manifest));
        }
        assert_eq!(DA_MANIFEST.required_items, COMPILED_REQUIRED_ITEMS);
        assert_eq!(DA_ONNX_MANIFEST.required_items, ONNX_REQUIRED_ITEMS);
        // Klang's export of the same architecture: same file names and front end.
        let names = |m: &ModelManifest| m.files.iter().map(|f| f.path).collect::<Vec<_>>();
        assert_eq!(names(&DA_ONNX_MANIFEST), names(&ONNX_MANIFEST));
        assert_eq!(model_dir_env(PianissimoModel::Danish), DA_MODEL_DIR_ENV);
        assert_ne!(DA_MODEL_DIR_ENV, MODEL_DIR_ENV);
    }

    #[test]
    fn norwegian_manifests_are_pinned_complete_and_distinct_from_swedish() {
        let hex40 = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let hex64 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        for (manifest, repo) in [
            (&NO_MANIFEST, "KlangAI/pianissimo-no-coreml"),
            (&NO_ONNX_MANIFEST, "KlangAI/pianissimo-no-onnx"),
        ] {
            let ModelSource::Files { base_url } = manifest.source else {
                panic!("{} must be a pinned file list", manifest.model_id);
            };
            let prefix = format!("https://huggingface.co/{repo}/resolve/");
            let commit = base_url.strip_prefix(&prefix).expect("pinned repository");
            assert!(hex40(commit), "{base_url} is not pinned to a commit");
            assert!(!manifest.is_placeholder());
            assert!(manifest.attribution.contains("KlangAI/pianissimo-no"));
            for file in manifest.files {
                assert!(hex64(file.sha256) && file.size > 0, "{}", file.path);
            }
            for item in manifest.required_items {
                assert!(
                    manifest.files.iter().any(
                        |file| file.path == *item || file.path.starts_with(&format!("{item}/"))
                    ),
                    "{item} is required but not downloaded"
                );
            }
            // Never shares an installed directory with a Swedish artifact.
            assert!(![MODEL_ID, ONNX_MODEL_ID, DA_MODEL_ID, DA_ONNX_MODEL_ID]
                .contains(&manifest.model_id));
            assert!(!is_swedish(manifest));
        }
        assert_eq!(NO_MANIFEST.required_items, COMPILED_REQUIRED_ITEMS);
        assert_eq!(NO_ONNX_MANIFEST.required_items, ONNX_REQUIRED_ITEMS);
        // Klang's export of the same architecture: same file names and front end.
        let names = |m: &ModelManifest| m.files.iter().map(|f| f.path).collect::<Vec<_>>();
        assert_eq!(names(&NO_ONNX_MANIFEST), names(&ONNX_MANIFEST));
        assert_eq!(NO_MANIFEST.versioned_id(), "pianissimo-no-coreml-d93fe7c");
        assert_eq!(
            NO_ONNX_MANIFEST.versioned_id(),
            "pianissimo-no-onnx-787efb7"
        );
        assert_eq!(model_dir_env(PianissimoModel::Norwegian), NO_MODEL_DIR_ENV);
        assert_ne!(NO_MODEL_DIR_ENV, MODEL_DIR_ENV);
    }

    #[test]
    fn file_list_download_verifies_installs_atomically_and_writes_attribution() {
        let root = tmp();
        let models = root.path().join("Models");
        let manifest = files_manifest(&ONNX_FIXTURE);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        let dir = block_on(run_download(&manifest, &models, None, None, seen.clone())).unwrap();

        assert_eq!(dir, models.join("pianissimo-sv-onnx-test1"));
        assert!(is_downloaded_in(&manifest, &dir));
        verify_in(&manifest, &dir, true).unwrap();
        let notice = fs::read_to_string(dir.join(ATTRIBUTION_FILE)).unwrap();
        assert!(notice.contains("CC BY 4.0") && notice.contains("Klang AI AB"));
        let leftovers: Vec<_> = fs::read_dir(&models)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let seen = seen.lock().unwrap();
        let total: u64 = ONNX_FIXTURE.iter().map(|(_, b)| b.len() as u64).sum();
        assert!(seen.iter().all(|(_, t)| *t == total));
        assert_eq!(
            seen.last().unwrap().0,
            total,
            "progress is aggregated across files"
        );
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0));
    }

    #[test]
    fn corrupt_downloaded_file_leaves_no_install_and_no_staging() {
        let root = tmp();
        let models = root.path().join("Models");
        let manifest = files_manifest(&ONNX_FIXTURE);
        let seen = Default::default();

        let error = block_on(run_download(
            &manifest,
            &models,
            Some("vocab.txt"),
            None,
            seen,
        ))
        .unwrap_err();

        assert!(error.to_string().contains("integrity"), "{error}");
        assert!(!installed_dir_in(&manifest, &models).exists());
        assert_eq!(fs::read_dir(&models).unwrap().count(), 0);
    }

    #[test]
    fn failed_fetch_keeps_a_previous_install_intact() {
        let root = tmp();
        let models = root.path().join("Models");
        let manifest = files_manifest(&ONNX_FIXTURE);
        let dir = block_on(run_download(
            &manifest,
            &models,
            None,
            None,
            Default::default(),
        ))
        .unwrap();
        fs::write(dir.join("config.json"), b"XX").unwrap(); // same size, wrong bytes
        assert!(verify_in(&manifest, &dir, true).is_err());

        let error = block_on(run_download(
            &manifest,
            &models,
            None,
            Some("config.json"),
            Default::default(),
        ))
        .unwrap_err();
        assert!(error.to_string().contains("network down"), "{error}");
        assert_eq!(
            fs::read(dir.join("config.json")).unwrap(),
            b"XX",
            "untouched on failure"
        );

        // A later successful run replaces the corrupt directory.
        let dir = block_on(run_download(
            &manifest,
            &models,
            None,
            None,
            Default::default(),
        ))
        .unwrap();
        verify_in(&manifest, &dir, true).unwrap();
        assert_eq!(fs::read_dir(&models).unwrap().count(), 1);
    }

    #[test]
    fn archive_manifests_have_no_per_file_urls_and_reject_file_downloads() {
        let root = tmp();
        let models = root.path().join("Models");
        let error = block_on(run_download(
            &MANIFEST,
            &models,
            None,
            None,
            Default::default(),
        ))
        .unwrap_err();
        assert!(error.to_string().contains("per-file"), "{error}");
        assert_eq!(fs::read_dir(&models).unwrap().count(), 0);
    }

    #[test]
    fn onnx_override_needs_the_onnx_items() {
        let root = tmp();
        assert!(!override_is_usable(&ONNX_MANIFEST, root.path()));
        for item in ONNX_REQUIRED_ITEMS {
            fs::write(root.path().join(item), b"x").unwrap();
        }
        assert!(override_is_usable(&ONNX_MANIFEST, root.path()));
        assert!(!override_is_usable(&MANIFEST, root.path()));
    }

    fn installed_fixture(manifest: &ModelManifest, archive: &Path, models: &Path) -> PathBuf {
        install_archive_in(manifest, archive, models).unwrap()
    }

    #[test]
    fn crash_between_renames_restores_previous_install() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = installed_fixture(&manifest, &archive, &models);
        // Simulate a crash after step 1: old install moved aside, nothing promoted.
        let backup = models.join(format!("{}{PREVIOUS_MARKER}crash", manifest.versioned_id()));
        fs::rename(&dir, &backup).unwrap();
        assert!(!is_downloaded_in(&manifest, &dir));

        recover_in(&manifest, &models);

        assert!(is_downloaded_in(&manifest, &dir));
        verify_in(&manifest, &dir, false).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn verified_final_install_deletes_stale_backups() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = installed_fixture(&manifest, &archive, &models);
        let backup = models.join(format!("{}{PREVIOUS_MARKER}old", manifest.versioned_id()));
        fs::create_dir_all(&backup).unwrap();

        recover_in(&manifest, &models);

        assert!(!backup.exists());
        assert!(is_downloaded_in(&manifest, &dir));
    }

    #[test]
    fn corrupt_backup_is_not_restored() {
        let root = tmp();
        let models = root.path().join("Models");
        fs::create_dir_all(&models).unwrap();
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let backup = models.join(format!("{}{PREVIOUS_MARKER}bad", manifest.versioned_id()));
        fs::create_dir_all(&backup).unwrap();
        recover_in(&manifest, &models);
        assert!(!installed_dir_in(&manifest, &models).exists());
    }

    #[test]
    fn failed_promotion_restores_old_install() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = installed_fixture(&manifest, &archive, &models);
        let missing_root = models.join("does-not-exist");
        assert!(promote_in(&missing_root, &dir).is_err());
        assert!(is_downloaded_in(&manifest, &dir));
        assert!(previous_backups(&manifest, &models).is_empty());
    }

    #[test]
    fn stale_staging_dirs_are_removed_but_install_kept() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest = manifest_for(&FIXTURE, &archive);
        let dir = installed_fixture(&manifest, &archive, &models);
        let staging = models.join(format!("{STAGING_PREFIX}abc"));
        fs::create_dir_all(staging.join("junk")).unwrap();
        let legacy = models.join(format!("{LEGACY_TRASH_PREFIX}abc"));
        fs::create_dir_all(&legacy).unwrap();

        // Another model's staging directory: a download that may be running.
        let other_id = ALL_MODEL_IDS
            .into_iter()
            .find(|id| *id != manifest.model_id)
            .unwrap();
        let other = models.join(format!("{STAGING_PREFIX}{other_id}-abc"));
        fs::create_dir_all(other.join("Encoder.mlmodelc/weights")).unwrap();
        let own = staging_dir_in(&manifest, &models);
        fs::create_dir_all(&own).unwrap();

        // Fresh dirs survive the default age guard.
        remove_stale_staging(&manifest, &models, STALE_STAGING_AGE);
        assert!(staging.exists() && own.exists());

        // A successful install leaves fresh ones alone: they may be another
        // process's download in progress, of this model or another.
        cleanup_superseded(&manifest, &models);
        assert!(staging.exists() && own.exists() && other.exists());

        remove_stale_staging(&manifest, &models, std::time::Duration::ZERO);
        assert!(!staging.exists());
        assert!(!legacy.exists());
        assert!(!own.exists());
        assert!(other.exists(), "another model's download must survive");
        assert!(is_downloaded_in(&manifest, &dir));
    }

    #[test]
    fn staging_directories_are_named_after_their_model() {
        for manifest in [
            &MANIFEST,
            &ONNX_MANIFEST,
            &DA_MANIFEST,
            &DA_ONNX_MANIFEST,
            &NO_MANIFEST,
            &NO_ONNX_MANIFEST,
        ] {
            let dir = staging_dir_in(manifest, Path::new("/m"));
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(staging_kind(&name, manifest), Some(Staging::Own));
            for other in [
                &MANIFEST,
                &ONNX_MANIFEST,
                &DA_MANIFEST,
                &DA_ONNX_MANIFEST,
                &NO_MANIFEST,
                &NO_ONNX_MANIFEST,
            ] {
                if other.model_id != manifest.model_id {
                    assert_eq!(staging_kind(&name, other), Some(Staging::Other));
                }
            }
        }
        assert_eq!(
            staging_kind(".pianissimo-extract-0b5e-uuid", &DA_MANIFEST),
            Some(Staging::Unowned)
        );
        assert_eq!(staging_kind("pianissimo-sv-coreml-r1", &MANIFEST), None);
    }

    #[tokio::test]
    async fn download_fails_on_insufficient_space_before_network() {
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest: &'static ModelManifest =
            Box::leak(Box::new(manifest_for(&FIXTURE, &archive)));
        let result = download_in(manifest, &models, |_| Some(1), |_, _| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("Not enough free disk space"), "{message}");
        assert!(message.contains("GB"), "{message}");
        assert!(!models
            .join(format!("{}.zip", manifest.versioned_id()))
            .exists());
    }

    /// `#[tokio::test]` runs a current-thread runtime, so preparation done
    /// inline would call the free-space probe on this very thread. The probe
    /// runs after directory creation, crash recovery and the check of an
    /// existing install, in the same blocking step.
    #[tokio::test]
    async fn download_preparation_runs_off_the_async_executor() {
        let executor = std::thread::current().id();
        let root = tmp();
        let models = root.path().join("Models");
        let archive = build_zip(root.path(), &FIXTURE);
        let manifest: &'static ModelManifest =
            Box::leak(Box::new(manifest_for(&FIXTURE, &archive)));
        let probed_on = std::sync::Arc::new(std::sync::Mutex::new(None));

        let result = download_in(
            manifest,
            &models,
            {
                let probed_on = probed_on.clone();
                move |_: &Path| {
                    *probed_on.lock().unwrap() = Some(std::thread::current().id());
                    Some(1)
                }
            },
            |_, _| {},
        )
        .await;

        assert!(result.is_err(), "one free byte cannot fit the model");
        let probed_on = probed_on
            .lock()
            .unwrap()
            .expect("free space was never probed");
        assert_ne!(
            probed_on, executor,
            "download preparation ran on the async executor thread"
        );
    }

    #[test]
    fn unknown_free_space_does_not_block() {
        ensure_free_space(u64::MAX, None).unwrap();
        assert!(ensure_free_space(100, Some(99)).is_err());
        ensure_free_space(100, Some(100)).unwrap();
    }

    #[test]
    fn onnx_file_list_install_recovers_after_crash_between_renames() {
        let root = tmp();
        let models = root.path().join("Models");
        let manifest = files_manifest(&ONNX_FIXTURE);
        let dir = block_on(run_download(
            &manifest,
            &models,
            None,
            None,
            Default::default(),
        ))
        .unwrap();
        // Crash after step 1 of promotion: old install only under the backup name.
        let backup = models.join(format!("{}{PREVIOUS_MARKER}crash", manifest.versioned_id()));
        fs::rename(&dir, &backup).unwrap();
        assert!(!is_downloaded_in(&manifest, &dir));

        recover_in(&manifest, &models);

        assert!(is_downloaded_in(&manifest, &dir));
        verify_in(&manifest, &dir, true).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn file_list_space_need_is_file_sizes_plus_margin() {
        let manifest = files_manifest(&ONNX_FIXTURE);
        let total: u64 = ONNX_FIXTURE.iter().map(|(_, b)| b.len() as u64).sum();
        assert_eq!(required_space(&manifest), total + total / 10);
    }
}
