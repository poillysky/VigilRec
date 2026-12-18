//! vigilrec-sources：L1 平台适配层。
//!
//! 适配器是「无状态翻译层」：probe（探测）+ resolve（产 StreamPlan）。
//! 平台差异全部收敛进 [`types::StreamPlan`]，capture 只消费 plan，不按平台名分支。

pub mod adapter;
pub mod adapters;
pub mod add_model;
pub mod behavior;
pub mod capability;
pub mod cdn;
pub mod error;
pub mod health;
pub mod htmlx;
pub mod jsonx;
pub mod kiwi;
pub mod lineage;
pub mod platform_ops;
pub mod plugin;
pub mod quality;
pub mod registry;
pub mod retry;
pub mod room_url;
pub mod roundoutcome;
pub mod sidecar;

pub use retry::RetryPolicy;
pub mod status;
pub mod types;

pub use adapter::{AdapterCtx, LegEndpoints, SourceAdapter};
pub use add_model::{
    add_model_for, all_add_models, AddModel, CandidatePage, CandidateQuery, CandidateRoom,
    SelectorSpec,
};
pub use capability::{PlatformCapability, PlatformField, PlatformKind};
pub use cdn::{cdn_candidates_for, CdnCandidateFn};
pub use error::SourceError;
pub use lineage::{
    checklist, classify_protocols, form_matches_protocols, group_by_lineage, lineage_of, plan_for,
    platforms_of, AdmissionPlan, AdmissionStep, Lineage, PlatformForm, Priority, FSW_PLATFORMS,
    NSFW_PLATFORMS, PRIVATE_PLATFORMS,
};
pub use registry::AdapterRegistry;
pub use status::{from_live, Signals, StatusMap};
pub use types::{
    Container, DashPlan, DirectPlan, FlvPlan, GuestKind, HlsKeys, HlsPlan, KeyDecoder, LiveStatus,
    MouflonSpec, NativeGuestPlan, NativePlan, OnlineKind, Probe, ProbeData, ProbeFlags, ProxyLeg,
    RoomRef, RtmpPlan, StreamPlan, VariantPolicy, WebRtcPlan,
};
