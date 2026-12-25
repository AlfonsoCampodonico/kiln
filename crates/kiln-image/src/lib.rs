//! kiln images: the OCI → kiln conversion pipeline, image format, inspect, import,
//! registry convert, pull and push, the init layer and the scratch disk.
#![forbid(unsafe_code)]

pub mod artifacts;
mod boundary;
mod convert;
mod ctx;
mod decompress;
mod error;
mod import;
mod init;
mod load;
mod pipeline;
pub mod rebase;
mod registry;
pub mod scratch;
pub mod types;

pub use convert::{
    BaseImage, Boot, BootLayers, ConvertOptions, Converted, LayerReport, LayerSource, StoredLayers, convert_image,
    fetch_boot_layers, with_boot_layers,
};
pub use error::{ImageError, Result};
pub use import::{ImportReport, import_image, import_untagged};
pub use init::init_layer;
pub use load::{KilnManifest, Loaded, load, load_manifest, resolve_name};
pub use pipeline::{LocalRequest, Output, convert_local, convert_resolved};
pub use rebase::{RebaseRequest, Rebased, rebase};
pub use registry::{RegistryRequest, TransferReport, convert_registry, pull_image, push_image};
