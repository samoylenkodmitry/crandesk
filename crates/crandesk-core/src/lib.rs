//! Core platform-independent CranDesk algorithms:
//! dirty-tile LZ4 codec, multi-path RTT selection, adaptive tile/video switching,
//! latency percentile histograms, and trusted peer store.

pub mod adaptive;
pub mod pairing;
pub mod path_select;
pub mod stats;
pub mod tile;

pub use adaptive::{AdaptiveController, StreamChoice};
pub use pairing::{TrustStore, TrustedPeer, default_config_dir, load_or_create_identity};
pub use path_select::{PathSample, PathSelector, SelectedPath};
pub use stats::{LatencyHistogram, LatencySnapshot};
pub use tile::{
    DEFAULT_TILE_SIZE, DirtyTile, FrameBuffer, TileDecoder, TileEncoder, TilePacketAssembler,
    TileReassemblyError, packetize_tiles,
};
