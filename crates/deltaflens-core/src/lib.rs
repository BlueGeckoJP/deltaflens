//! UI-independent core of deltaflens.
//!
//! This crate must not depend on gpui.

mod clipboard;
mod command;
mod decode;
mod downscale;
mod explorer;
mod folder;
mod history;
mod id;
mod layout;
mod lru;
mod pane;
pub mod platform;
mod playback;
mod preset;
mod session;
mod settings;
mod tab;
#[cfg(test)]
mod test_util;
mod tiles;
mod video;
mod view;
mod workspace;

pub use clipboard::{png_for_clipboard, run_with_input};
pub use command::{PATH_PLACEHOLDER, external_command};
pub use decode::{
    AnimationInfo, DecodedFrame, DecodedImage, FrameSource, LoopCount, decode, is_supported_image,
    open_animation, thumbnail,
};
pub use downscale::{VideoScale, downscale, downscaled_size};
pub use explorer::{Entry, EntryKind, Sort, SortKey, SortOrder, list_entries, sort_entries};
pub use folder::{Direction, list_media, neighbor_media, prefetch_images};
pub use history::History;
pub use id::{PaneId, TabId};
pub use layout::{Axis, DropZone, Layout, Side, drop_zone};
pub use lru::LruCache;
pub use pane::Pane;
pub use platform::DmaBufFrame;
pub use playback::{
    Advance, DEFAULT_PLAYBACK_SPEED, PlaybackState, PlaybackStatus, effective_delay, format_speed,
    parse_speed, scale_delay,
};
pub use preset::Preset;
pub use session::Session;
pub use settings::{
    FolderIcon, IMAGE_CACHE_MIBS, Settings, THUMBNAIL_SIZES, ThemeChoice, VerticalTabs,
};
pub use tab::{Tab, TabContent};
pub use tiles::{TileRect, cut_tiles, overview_size, tile_rects, visible_tiles};
pub use video::{
    DEFAULT_VOLUME, DmaBufFormat, DmaBufPixelFormat, DmaBufPlane, DmaBufTarget, SEEK_STEP,
    SeekDirection, VOLUME_STEP, VideoEvent, VideoFrame, VideoFrameData, VideoPlayer, VideoStart,
    VideoState, format_position, is_supported_media, is_supported_video, position_at,
    position_fraction, relative_seek, volume_at,
};
pub use view::{Point, Rect, Size, ViewTransform};
pub use workspace::{TabGroup, Workspace};
