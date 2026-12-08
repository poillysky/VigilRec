//! vigilrec-sources：L1 平台适配层。
//!
//! 适配器是「无状态翻译层」：probe（探测）+ resolve（产 StreamPlan）。
//! 平台差异全部收敛进 [`types::StreamPlan`]，capture 只消费 plan，不按平台名分支。

pub mod adapter;
pub mod adapters;
pub mod capability;
pub mod cdn;
pub mod error;
pub mod health;
pub mod kiwi;
pub mod lineage;
pub mod quality;
pub mod registry;
pub mod roundoutcome;
pub mod types;

pub use adapter::{AdapterCtx, LegEndpoints, SourceAdapter};
pub use capability::{PlatformCapability, PlatformField, PlatformKind};
pub use cdn::hls_cdn_candidates;
pub use error::SourceError;
pub use lineage::{
    checklist, classify_protocols, form_matches_protocols, plan_for, AdmissionPlan, AdmissionStep,
    PlatformForm, Priority,
};
pub use registry::AdapterRegistry;
pub use types::{
    Container, DashPlan, DirectPlan, FlvPlan, HlsPlan, KeyDecoder, LiveStatus, MouflonSpec,
    NativePlan, Probe, ProbeData, ProxyLeg, RoomRef, RtmpPlan, StreamPlan, VariantPolicy,
    WebRtcPlan,
};
