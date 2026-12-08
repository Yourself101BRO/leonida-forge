//! Windows that open on their own, next to the explorer.

pub mod animation;
mod animation_picker;
pub mod binary;
mod bones;
mod dictionary;
#[cfg(test)]
pub(crate) mod fixtures;
mod image;
pub mod media;
pub mod media_audio;
pub mod metadata;
mod model;
mod playback_panel;
mod pose;
mod pose_panel;
mod renderer_demo;
pub mod text;
pub mod texture;
pub mod video;
mod video_audio;
mod viewport;

pub use animation_picker::AnimationPicker;
#[cfg(test)]
pub use animation_picker::solo_binding;
pub use binary::BinaryInspector;
pub use bones::{BonePanel, BoneRow};
pub use dictionary::DictionaryViewer;
pub use image::ImageViewer;
pub use model::ModelViewer;
#[cfg(test)]
pub use playback_panel::PlaybackCore;
pub use playback_panel::{PlaybackPanel, binding_sentence};
pub use pose::{PoseDisplay, PoseFrame};
pub use renderer_demo::RendererDemo;
