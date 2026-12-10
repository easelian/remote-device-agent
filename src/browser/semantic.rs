//! Explicitly selected semantic_dom_v1 profile. The public v1 path
//! keeps its own compatibility algorithm until capability v2 is negotiated.
#![allow(dead_code)] // Native probes and unsupported platform builds retain the shared contract.
pub(crate) mod accessibility;
pub(crate) mod actionability;
pub(crate) mod evidence;
mod page;
pub(crate) mod policy;
pub(crate) mod program;
pub(crate) mod styles;
pub(crate) mod surface;
pub(crate) mod task_events;
pub(crate) mod types;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use page::HumanPermit;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    feature = "experimental-browser-bidi"
))]
pub(crate) use page::SubmitRecordBinding;
#[allow(unused_imports)]
pub(crate) use page::{
    Acknowledgement, Action, Continuation, Observation, Page, ReadFrames, Reference, Row,
};
pub(crate) use page::{Coordination, DragEndpoint, check_drag_endpoints};
pub(crate) use types::*;

use super::{Result, control::Control};
use std::{future::Future, sync::Arc, time::Instant};

/// The common coordinator consumes typed page facts and input intentions only.
/// Each adapter owns native identities and the shared transport submission gate.
pub(crate) trait Port: Clone + Send + Sync + 'static {
    fn coordination(&self) -> Arc<Coordination>;
    fn authorize(&self, control: Arc<Control>, epoch: u64, human: bool) -> Self;
    fn tracked(&self) -> (Self, Arc<std::sync::atomic::AtomicBool>);
    fn connected(&self) -> bool;
    fn stop(&self);
    fn pending(&self) -> usize;
    fn frames(&self, deadline: Instant) -> impl Future<Output = Result<Vec<Frame>>> + Send;
    fn refresh(
        &self,
        frame: &Frame,
        deadline: Instant,
    ) -> impl Future<Output = Result<Frame>> + Send;
    fn target(
        &self,
        frame: &Frame,
        node: u64,
        deadline: Instant,
    ) -> impl Future<Output = Result<Geometry>> + Send;
    fn program(
        &self,
        frame: &Frame,
        program: program::Program,
        deadline: Instant,
    ) -> impl Future<Output = Result<program::Output>> + Send;
    fn native_accessibility(
        &self,
        _frame: &Frame,
        _node: u64,
        _facts: &evidence::Node,
        _coverage: &mut evidence::Coverage,
        _deadline: Instant,
    ) -> impl Future<Output = Result<accessibility::Snapshot>> + Send {
        async { Err(super::Failure::new("browser_feature_unsupported")) }
    }
    fn native_styles(
        &self,
        _frame: &Frame,
        _node: u64,
        _property: styles::StyleProperty,
        _scope: styles::StyleScope,
        _deadline: Instant,
    ) -> impl Future<Output = Result<styles::StyleSnapshot>> + Send {
        async { Err(super::Failure::new("browser_feature_unsupported")) }
    }
    /// Own the entire native input sequence and release its held sources before
    /// returning. Page runs this future in a session-owned task, not the caller.
    fn input(
        &self,
        frame: &Frame,
        input: NativeInput,
        deadline: Instant,
    ) -> impl Future<Output = Result<()>> + Send;
}

#[cfg(test)]
mod tests;
