//! Browser sessions and the operations on one that the three calls of the AI are built from.
use super::*;
use crate::browser::{
    selection::{Backend, Selection},
    semantic::{self as sem, Port as _},
};
use sem::surface::{Focus, Metadata};
mod action_view;
mod capture;
mod compact;
#[cfg(test)]
mod compact_tests;
mod evidence;
mod file_approval;
pub(super) mod front;
mod human;
mod native;
mod overview;
#[cfg(test)]
mod overview_tests;
mod pixels;
mod presentation;
mod submit;
mod visual;

pub(super) struct Slot {
    owner: String,
    user: String,
    selection: Selection,
    profile_name: Option<String>,
    coordination: Arc<sem::Coordination>,
    control: Arc<Control>,
    closing: AtomicBool,
    human_held: AtomicBool,
    /// Set while a pause that followed an input of unknown outcome is still to
    /// be lifted for the AI. A pause a person or the AI asked for never sets it.
    unsettled: AtomicBool,
    active: Mutex<String>,
    port: Mutex<Option<native::Port>>,
    /// What the tab named here has reported since the AI was last given
    /// control: its console and its requests.
    journal: Mutex<Option<(String, sem::task_events::Sink)>>,
    /// What each reference given to the AI stood for, so that one the page
    /// has outlived can be found again by its meaning.
    meanings: Mutex<front::Meanings>,
    /// The latest one-use screenshot token issued for a tab by `browser_see`.
    last_visual_frame: Mutex<Option<(String, String)>>,
    /// The latest complete compact reading of a tab, for `filter: "changes"`.
    last_page: Mutex<Option<front::LastPage>>,
    session: AsyncMutex<Session>,
    _storage_lock: Arc<crate::profile_lock::ProfileLocks>,
}
type Carried = (
    HashMap<String, sem::Reference>,
    HashMap<String, sem::Context>,
    Vec<sem::Frame>,
);
struct Session {
    native: Option<native::Session>,
    active: String,
    references: HashMap<String, sem::Reference>,
    short_references: (String, u64),
    reference_tab: Option<String>,
    /// References issued by the operation in progress, with what they name.
    issued: Vec<(String, front::Meaning)>,
    frames: HashMap<String, sem::Context>,
    /// The frame tree at the latest observation, for the view after an action.
    observed_frames: Vec<sem::Frame>,
    /// What an action that asked for a view set aside: the references, frame
    /// IDs and frame tree of the observation it acted on. A view that
    /// establishes what changed puts them back.
    carried: Option<Carried>,
    cursor: Option<(String, sem::Continuation, sem::Query)>,
    presentation: presentation::Cache,
    evidence: evidence::Registry,
    task_events: Option<capture::Capture>,
    visual_frame: Option<visual::Frame>,
    human: Option<human::Lease>,
    touched: Instant,
}
impl Session {
    fn invalidate(&mut self) {
        self.clear_references();
        self.presentation.clear();
        self.evidence.clear();
        self.visual_frame = None;
    }
    fn clear_references(&mut self) {
        self.references.clear();
        self.reference_tab = None;
        self.frames.clear();
        self.observed_frames.clear();
        self.carried = None;
        self.cursor = None;
    }
    async fn close(&mut self) -> Result<()> {
        if let Some(native) = &mut self.native {
            native.close().await?;
        }
        self.native = None;
        self.invalidate();
        self.task_events = None;
        self.human = None;
        Ok(())
    }
    fn reference(&self, id: &str, tab: &str) -> Result<sem::Reference> {
        if self.reference_tab.as_deref() != Some(tab) {
            return Err(Failure::new("browser_stale_reference"));
        }
        self.references
            .get(id)
            .cloned()
            .ok_or_else(|| Failure::new("browser_stale_reference"))
    }
}
impl Slot {
    fn port(&self) -> Result<native::Port> {
        self.port
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Failure::new("browser_busy"))
    }
    fn pause(&self) {
        *self.last_visual_frame.lock().unwrap() = None;
        *self.last_page.lock().unwrap() = None;
        self.coordination.pause();
    }
    async fn lock_for_handoff(
        &self,
        deadline: Instant,
    ) -> Result<tokio::sync::MutexGuard<'_, Session>> {
        if let Ok(session) = self.session.try_lock() {
            return Ok(session);
        }
        let epoch = self.coordination.fence_active_ai();
        // A gesture may already own native input. Its caller and the person
        // taking over need the pending receipt while the gesture settles.
        if !self.human_held.load(Ordering::Acquire)
            && self
                .port()
                .is_ok_and(|port| sem::Page::new(port).input_pending())
        {
            return Err(Failure::unknown("browser_input_pending"));
        }
        let session = tokio::time::timeout_at(deadline.into(), self.session.lock())
            .await
            .map_err(|_| Failure::unknown("browser_input_pending"))?;
        if self.control.snapshot() != (epoch, true) {
            return Err(Failure::new("browser_control_changed"));
        }
        Ok(session)
    }
    fn stop(&self) {
        self.pause();
        self.closing.store(true, Ordering::Release);
        // Fence new input immediately; native close must retain its graceful
        // transport path so named browser databases can flush before exit.
    }
    fn listing(&self, id: &str) -> Value {
        let (epoch, paused) = self.control.snapshot();
        let state = if self.closing.load(Ordering::Acquire) {
            "closing"
        } else {
            match self.port() {
                Ok(p) if p.connected() => "ready",
                Ok(_) => "lost",
                Err(_) => "opening",
            }
        };
        json!({"session_id":id,"selection":self.selection,"state":state,"control_epoch":epoch,"controller":if paused{"paused"}else{"ai"},"profile_name":self.profile_name})
    }
}
fn token() -> Result<String> {
    crate::random::hex_token::<16>().map_err(crate::browser::io_error)
}
fn capability(settings: &Settings, backend: Backend) -> Value {
    let mut actions = vec![
        "attach_file",
        "navigate",
        "click",
        "fill",
        "paste",
        "press",
        "select",
        "check",
        "scroll",
        "hover",
        "hover_submit_icon",
        "visual_click",
        "visual_hover",
        "visual_drag",
        "dialog",
        "new_tab",
        "close_tab",
        "select_tab",
    ];
    if backend == Backend::Cdp {
        actions.push("drag");
    }
    let caps = json!({"managed_lifecycle":true,"document_identity":true,"observation":true,"input":true,"screenshot":true,
        "dialogs":true,"human_takeover":true,"navigation_policy":true,"conservative_recovery":true,
        "download_cancellation":if backend==Backend::Bidi{"session"}else{"file"},"max_tabs":8,"max_frames":32,"named_profiles":settings.persistent_profiles,"uploads":settings.uploads,"downloads":settings.downloads,"native_ax":backend==Backend::Cdp,"devtools":false,
        "human_text":"focused_native_text_controls","network_isolation":false,"observed_connection_address":false,
        "actions":actions,
        "fill":"native_text_edit","select":"validated_native_form_value","scroll_scope":"main_document",
        "extensions":{"exception_locations":crate::browser::selection::extension(None),"task_events":{"version":1,"available":true,"categories":["console","network"]},"action_capture":{"version":1,"available":true},"network_progress":{"version":1,"available":true,"reason":null},"actionability":crate::browser::selection::extension(None),
            "observation_delta":crate::browser::selection::extension(None),
            "scoped_scroll":crate::browser::selection::extension(None), "ref_hover":crate::browser::selection::extension(None),
            "dom_evidence":crate::browser::selection::extension(None),
            "form_validation":crate::browser::selection::extension(None),
            "virtual_list":crate::browser::selection::extension(None),
            "record_wait":crate::browser::selection::extension(None),
            "ref_drag":crate::browser::selection::extension((backend==Backend::Bidi).then_some("browser_feature_unsupported")),
            "matched_styles":crate::browser::selection::extension((backend==Backend::Bidi).then_some("browser_feature_unsupported")),
            "ancestor_styles":crate::browser::selection::extension((backend==Backend::Bidi).then_some("browser_feature_unsupported")),
            "native_ax":crate::browser::selection::extension((backend==Backend::Bidi).then_some("browser_feature_unsupported"))}});
    crate::browser::selection::with_input_extensions(caps, None)
}
fn same_frames(a: &[sem::Frame], b: &[sem::Frame]) -> bool {
    a.len() == b.len() && a.iter().all(|f| b.contains(f))
}
const READ_BACKOFF: Duration = Duration::from_millis(25);

fn can_retry_read(error: &Failure, retries: u8, remaining: Duration) -> bool {
    retries < 4
        && remaining > READ_BACKOFF
        && matches!(
            error.code,
            "browser_stale_reference" | "browser_command_failed"
        )
}

/// A read sends no effect command, so one the browser rejected has changed
/// nothing. It is reported as not sent and the session stays with the AI.
fn settle_read(operation: &str, mut error: Failure) -> Failure {
    if error.code == "browser_command_failed"
        && matches!(
            operation,
            "browser_observe"
                | "browser_wait"
                | "browser_inspect"
                | "browser_evidence"
                | "browser_screenshot"
        )
    {
        error.state = "not_sent";
    }
    error
}

#[cfg(test)]
#[test]
fn reads_retry_only_transient_failures_with_time_left() {
    let time = Duration::from_secs(1);
    for code in ["browser_stale_reference", "browser_command_failed"] {
        let error = Failure::new(code);
        assert!(can_retry_read(&error, 3, time));
        assert!(!can_retry_read(&error, 4, time));
        assert!(!can_retry_read(&error, 0, READ_BACKOFF));
    }
    for code in [
        "browser_lost",
        "browser_control_changed",
        "browser_deadline",
    ] {
        assert!(!can_retry_read(&Failure::new(code), 0, time));
    }
}

#[cfg(test)]
#[test]
fn a_rejected_read_is_not_sent_and_a_rejected_action_stays_unknown() {
    for operation in [
        "browser_observe",
        "browser_wait",
        "browser_inspect",
        "browser_evidence",
        "browser_screenshot",
    ] {
        let error = settle_read(operation, Failure::unknown("browser_command_failed"));
        assert_eq!(error.state, "not_sent", "{operation}");
        assert_eq!(
            settle_read(operation, Failure::unknown("browser_lost")).state,
            "unknown"
        );
    }
    for operation in ["browser_act", "browser_capture"] {
        let error = settle_read(operation, Failure::unknown("browser_command_failed"));
        assert_eq!(error.state, "unknown", "{operation}");
    }
}

async fn sample_wait_condition(
    page: &sem::Page<native::Port>,
    params: &Value,
    deadline: Instant,
) -> Result<Option<Value>> {
    let (_, meta) = page.access(false)?.metadata(deadline).await?;
    if let Some(expected) = params["url_contains"].as_str() {
        return Ok(meta
            .url
            .contains(expected)
            .then(|| json!({"condition_observed":true,"url":meta.url})));
    }
    let Some(text) = params["text_contains"].as_str() else {
        return Ok(None);
    };
    let observation = page
        .observe(
            sem::Query {
                find: Some(text.into()),
                ..Default::default()
            },
            200,
            20000,
            None,
            deadline,
        )
        .await?;
    let matched = observation.rows.iter().any(|row| {
        row.facts.name.contains(text)
            || row
                .facts
                .value
                .as_ref()
                .is_some_and(|value| value.contains(text))
    });
    Ok(matched.then(|| json!({"condition_observed":true})))
}

async fn wait_record(
    page: &sem::Page<impl sem::Port>,
    session: &mut Session,
    tab: &str,
    epoch: u64,
    record: &Value,
    deadline: Instant,
) -> Result<Value> {
    let condition = RecordCondition::parse(record)?;
    let query = sem::evidence::Query::MatchRecord {
        node_id: condition.node_id.clone(),
        anchor_text: condition.anchor_text,
        expected_text: condition
            .expected_text
            .ok_or_else(|| Failure::new("browser_invalid_params"))?,
    };
    let interval = Duration::from_millis(100);
    let mut sampled = false;
    loop {
        let target = session.evidence.lookup(&condition.node_id, tab, epoch)?;
        // A delayed poll can wake with too little time for another native read.
        if sampled && deadline.saturating_duration_since(Instant::now()) <= interval {
            break;
        }
        let capture = match page.evidence(&query, Some(target), deadline).await {
            Ok(capture) => capture,
            Err(error)
                if sampled
                    && error.code == "browser_deadline"
                    && error.state == "not_sent"
                    && Instant::now() >= deadline =>
            {
                break;
            }
            Err(error) => return Err(error),
        };
        let [(_, sem::evidence::Raw::MatchRecord { matched, coverage })] =
            capture.records.as_slice()
        else {
            return Err(sem::types::decode());
        };
        sampled = true;
        if *matched && !coverage.truncated {
            return Ok(
                json!({"condition_observed":true,"condition":"record","node_id":condition.node_id}),
            );
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + interval).into()).await;
    }
    if page.control().snapshot() != (epoch, false) {
        return Err(Failure::new("browser_control_changed"));
    }
    if !page.access(false)?.connected() {
        return Err(Failure::unknown("browser_lost"));
    }
    Err(Failure::new("browser_condition_timeout"))
}
async fn capture(
    port: &native::Port,
    deadline: Instant,
) -> Result<(Value, Vec<sem::Frame>, sem::Frame, Metadata)> {
    let before = port.frames(deadline).await?;
    let (frame, meta) = port.metadata(deadline).await?;
    let mut image = port.screenshot(deadline).await?;
    if !same_frames(&before, &port.frames(deadline).await?) {
        return Err(Failure::new("browser_stale_frame"));
    }
    image["page"] = meta.public();
    image["page"]["tab_id"] = port.tab_id()?.into();
    Ok((image, before, frame, meta))
}
impl Browsers {
    pub(super) fn v2_list_profiles(&self, principal: &Principal) -> Result<Vec<(Backend, Value)>> {
        if !self.settings.persistent_profiles {
            return Err(Failure::new("browser_profile_disabled"));
        }
        self.prepare_storage()?;
        let root = self.root.as_deref().unwrap();
        let mut out = Vec::new();
        for backend in [Backend::Cdp, Backend::Bidi] {
            let scoped = crate::browser::process::prepare_v2(root, backend.id())?;
            let listed = self
                .profiles
                .list_scoped(&scoped, principal, backend.profile_scope())?;
            for item in listed["profiles"].as_array().into_iter().flatten() {
                out.push((backend, item.clone()));
            }
        }
        Ok(out)
    }
    pub(super) fn v2_delete_profile(
        &self,
        principal: &Principal,
        name: &str,
        backend: Backend,
    ) -> Result<()> {
        if !profiles::valid_name(name) {
            return Err(Failure::new("browser_invalid_params"));
        }
        if !self.settings.persistent_profiles {
            return Err(Failure::new("browser_profile_disabled"));
        }
        self.prepare_storage()?;
        let scoped =
            crate::browser::process::prepare_v2(self.root.as_deref().unwrap(), backend.id())?;
        self.profiles
            .delete_scoped(&scoped, principal, name, backend.profile_scope())
            .map(drop)
    }
    pub(super) fn v2_listing(&self, principal: &Principal, human: bool) -> Vec<Value> {
        self.v2_sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| {
                if human {
                    s.user == principal.user
                } else {
                    s.owner == principal.owner
                }
            })
            .map(|(id, s)| {
                let mut value = s.listing(id);
                value["capabilities"] = capability(&self.settings, s.selection.backend);
                value
            })
            .collect()
    }
    pub(super) async fn v2_open(
        &self,
        params: &Value,
        principal: &Principal,
        selection: Selection,
        deadline: Instant,
    ) -> Result<Value> {
        let info = self.info();
        if !info["v2"]["backends"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|b| b["id"] == selection.backend.id() && b["available"] == true)
        }) {
            return Err(Failure::new("browser_backend_unavailable"));
        }
        let profile_name = params["profile_name"].as_str();
        if profile_name.is_some() && !self.settings.persistent_profiles {
            return Err(Failure::new("browser_profile_disabled"));
        }
        self.admit(&params["url"])?;
        self.prepare_storage()?;
        let root = crate::browser::process::prepare_v2(
            self.root.as_deref().unwrap(),
            selection.backend.id(),
        )?;
        let id = token()?;
        let coordination = Arc::new(sem::Coordination::new());
        let slot = Arc::new(Slot {
            owner: principal.owner.clone(),
            user: principal.user.clone(),
            selection: selection.clone(),
            profile_name: profile_name.map(str::to_owned),
            control: coordination.control(),
            coordination: coordination.clone(),
            closing: AtomicBool::new(false),
            human_held: AtomicBool::new(false),
            unsettled: AtomicBool::new(false),
            active: Mutex::new(String::new()),
            port: Mutex::new(None),
            journal: Mutex::new(None),
            meanings: Mutex::new(front::Meanings::default()),
            last_visual_frame: Mutex::new(None),
            last_page: Mutex::new(None),
            session: AsyncMutex::new(Session {
                native: None,
                active: String::new(),
                references: HashMap::new(),
                short_references: (String::new(), 0),
                reference_tab: None,
                issued: Vec::new(),
                frames: HashMap::new(),
                observed_frames: Vec::new(),
                carried: None,
                cursor: None,
                presentation: presentation::Cache::default(),
                evidence: evidence::Registry::default(),
                task_events: None,
                visual_frame: None,
                human: None,
                touched: Instant::now(),
            }),
            _storage_lock: self.root_lock.lock().unwrap().as_ref().unwrap().clone(),
        });
        {
            let admission = self.admission.lock().unwrap();
            if !admission.online || admission.closing {
                return Err(Failure::new("browser_paused"));
            }
            let mut sessions = self.v2_sessions.lock().unwrap();
            if sessions.len() >= MAX_SESSIONS {
                return Err(Failure::new("browser_session_limit"));
            }
            sessions.insert(id.clone(), slot.clone());
        }
        let mut session = slot.session.lock().await;
        let result=async {
            let policy=sem::policy::Policy::with_lookup(self.settings.sites.clone(),self.lookup.clone()).through(self.settings.proxy.clone());
            let named=profile_name.map(|name|self.profiles.open_scoped(&root,principal,name,selection.backend.profile_scope())).transpose()?;
            let data=process::SessionData {named,proxy:self.settings.proxy.clone(),downloads:self.settings.downloads.then(||files::Downloads{files:self.files.clone(),principal:principal.clone(),session:id.clone(),control:slot.control.clone()})};
            let native=match selection.backend {
                Backend::Cdp=>native::Session::Cdp(crate::browser::engine::semantic_cdp::Session::launch_named(self.executable.as_deref().unwrap(),&root,&id,policy,coordination.clone(),data,deadline).await?),
                Backend::Bidi=>native::Session::Bidi(crate::browser::engine::bidi::page::Session::open_named(&std::env::current_exe().map_err(crate::browser::io_error)?,self.settings.firefox_executable.as_deref().unwrap(),&root,policy,coordination,data).await?),
            };
            let port=native.port();session.native=Some(native);*slot.port.lock().unwrap()=Some(port.clone());
            if slot.closing.load(Ordering::Acquire)||slot.control.snapshot()!=(1,false){return Err(Failure::new("browser_control_changed"));}
            let page=sem::Page::new(port.clone());
            // The handshake reads a real document stamp, between two readings
            // of the frames that must agree. No external navigation happens
            // before it. The picture a person watches is not taken here: it
            // costs every session some 40 ms, and a browser that cannot draw
            // one says so to the person who asks for it.
            {
                let reader=page.access(false)?;
                let before=reader.frames(deadline).await?;
                reader.metadata(deadline).await?;
                if !same_frames(&before,&reader.frames(deadline).await?){return Err(Failure::new("browser_stale_frame"));}
            }
            if let Some(url)=params["url"].as_str(){let url=url.to_owned();page.command(false,false,deadline,move|p|async move{p.navigate(&url,deadline).await}).await?;}
            if slot.control.snapshot()!=(1,false){return Err(Failure::unknown("browser_control_changed"));}
            session.active=port.tab_id()?;
            *slot.active.lock().unwrap()=session.active.clone();
            Ok(json!({"session_id":id,"tab_id":session.active,"control_epoch":1,"state":"ready","profile":if profile_name.is_some(){"named"}else{"temporary"},"profile_name":profile_name,"profile_id":profile_name.map(|n|selection.backend.profile_scope().id(principal,n)),
                "selection":selection,"capabilities":capability(&self.settings,selection.backend),"stage":"session_ready"}))
        }.await;
        if result.is_err() {
            slot.stop();
            if session.close().await.is_ok() {
                self.v2_sessions.lock().unwrap().remove(&id);
            }
        }
        drop(session);
        if result.is_ok() {
            let weak = Arc::downgrade(&slot);
            let all = Arc::downgrade(&self.v2_sessions);
            let id = id.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let (Some(slot), Some(all)) = (weak.upgrade(), all.upgrade()) else {
                        break;
                    };
                    if let Ok(mut s) = slot.session.try_lock() {
                        s.presentation.expire(Instant::now());
                        s.evidence.expire(Instant::now());
                        if s.native.is_none() {
                            break;
                        }
                        if s.touched.elapsed() >= IDLE {
                            slot.stop();
                            if s.close().await.is_ok() {
                                all.lock().unwrap().remove(&id);
                                break;
                            }
                        }
                    }
                }
            });
        }
        result
    }
    pub(super) async fn v2_execute(
        &self,
        operation: &str,
        params: &Value,
        principal: &Principal,
        deadline: Instant,
        operation_id: Option<&str>,
    ) -> Result<Value> {
        let id = params["session_id"]
            .as_str()
            .ok_or_else(|| Failure::new("browser_invalid_params"))?;
        let slot = self
            .v2_sessions
            .lock()
            .unwrap()
            .get(id)
            .filter(|s| s.owner == principal.owner)
            .cloned()
            .ok_or_else(|| Failure::new("browser_session_unavailable"))?;
        if operation == "browser_control" {
            return self.v2_control(id, &slot, params, deadline).await;
        }
        let (epoch, paused) = slot.control.snapshot();
        let port = slot.port()?;
        if slot.human_held.load(Ordering::Acquire) {
            return Err(Failure::new("browser_paused"));
        }
        if !port.connected() {
            slot.pause();
            return Err(Failure::unknown("browser_lost"));
        }
        if slot.selection.backend != Backend::Cdp && ref_drag_request(operation, params) {
            return Err(Failure::new("browser_feature_unsupported"));
        }
        if operation == "browser_tabs" {
            let value = json!({"session_id":id,"control_epoch":epoch,"active_tab":slot.active.lock().unwrap().clone(),"tabs":port.tabs(),"selection":slot.selection,
                "controller":if paused{"paused"}else{"ai"},"input_pending":port.pending()!=0});
            if slot.control.snapshot() != (epoch, paused) {
                return Err(Failure::new("browser_control_changed"));
            }
            return Ok(value);
        }
        let dialog = operation == "browser_act" && params["action"]["kind"] == "dialog";
        if slot.closing.load(Ordering::Acquire) || paused && !dialog {
            return Err(Failure::new("browser_paused"));
        }
        if params["control_epoch"].as_u64() != Some(epoch) {
            return Err(Failure::new("browser_control_changed"));
        }
        // A modal dialog may hold the originating input command open. Its
        // explicit recovery uses the emergency lane without that command's lock.
        if dialog {
            let tab = params["tab_id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| slot.active.lock().unwrap().clone());
            let page = sem::Page::new(port.for_tab(&tab)?);
            let dialog_id = params["action"]["dialog_id"].as_str().unwrap().to_owned();
            let accept = params["action"]["accept"].as_bool().unwrap();
            page.command(paused, true, deadline, move |p| async move {
                p.handle_dialog(&dialog_id, accept, deadline).await
            })
            .await?;
            return Ok(
                json!({"session_id":id,"control_epoch":epoch,"selection":slot.selection,"input_acknowledged":true,"business_result_verified":false}),
            );
        }
        let mut session = slot
            .session
            .try_lock()
            .map_err(|_| Failure::new("browser_busy"))?;
        if session.human.is_some() {
            return Err(Failure::new("browser_paused"));
        }
        session.touched = Instant::now();
        let tab = params["tab_id"]
            .as_str()
            .unwrap_or(&session.active)
            .to_owned();
        let port = port.for_tab(&tab)?;
        let page = sem::Page::new(port.clone());
        if !dialog && port.dialog().is_some() {
            return Err(Failure::new("browser_dialog_open"));
        }
        if !dialog && page.input_pending() {
            return Err(Failure::unknown("browser_input_pending"));
        }
        let wants_view = operation == "browser_act" && params["after_action_view"] == true;
        // Where the page's requests stood before the input, so that what the
        // input asked the site for can be waited for.
        let asked = wants_view
            .then(|| slot.journal.lock().unwrap().clone())
            .flatten()
            .and_then(|(_, sink)| Some((sink.journal_read(|log| log.latest())?, sink)));
        let mut prepared_presentation = None;
        let mut prepared_evidence = None;
        let result = async {
            match operation {
                "browser_capture" => {
                    let port = page.access(false)?;
                    let action = &params["action"];
                    if action["kind"] == "start" {
                        let capture = capture::Capture::start(
                            &session, &slot, &port, &tab, epoch, action, deadline, false,
                        )
                        .await?;
                        let value = capture.started();
                        session.task_events = Some(capture);
                        Ok(value)
                    } else {
                        capture::Capture::read_or_stop(
                            &session, &port, &tab, epoch, action, deadline,
                        )
                        .await
                    }
                }
                "browser_observe" => {
                    // A page that is still replacing its document can reject a read
                    // midway. A continued read cannot start over: its cursor is spent.
                    let fresh = params.get("cursor").is_none()
                        && params["within"]
                            .as_str()
                            .is_none_or(|id| session.frames.contains_key(id));
                    let mut retries = 0;
                    let (value, prepared) = loop {
                        match observe(&mut session, &page, &port, params, epoch, deadline).await {
                            Err(error)
                                if fresh
                                    && can_retry_read(
                                        &error,
                                        retries,
                                        deadline.saturating_duration_since(Instant::now()),
                                    )
                                    && page.access(false)?.connected() =>
                            {
                                retries += 1;
                                tokio::time::sleep(READ_BACKOFF * u32::from(retries)).await;
                            }
                            other => break other?,
                        }
                    };
                    prepared_presentation = prepared;
                    Ok(value)
                }
                "browser_evidence"
                    if matches!(
                        params["query"]["kind"].as_str(),
                        Some("read_submit_outcome" | "read_submit_feedback" | "read_submit_fields")
                    ) =>
                {
                    capture::Capture::submit_outcome(
                        &mut session,
                        &page,
                        &tab,
                        epoch,
                        &params["query"],
                        deadline,
                    )
                    .await
                }
                "browser_evidence"
                    if matches!(
                        params["query"]["kind"].as_str(),
                        Some(
                            "read_events"
                                | "read_event"
                                | "read_requests"
                                | "read_exception_location"
                        )
                    ) =>
                {
                    let port = page.access(false)?;
                    capture::Capture::read_or_stop(
                        &session,
                        &port,
                        &tab,
                        epoch,
                        &params["query"],
                        deadline,
                    )
                    .await
                }
                "browser_evidence" => {
                    let query = sem::evidence::Query::parse(&params["query"])?;
                    if (query.native_ax() || query.native_css())
                        && slot.selection.backend != Backend::Cdp
                    {
                        return Err(Failure::new("browser_feature_unsupported"));
                    }
                    let target = query
                        .id()
                        .map(|id| session.evidence.lookup(id, &tab, epoch))
                        .transpose()?;
                    let capture = page.evidence(&query, target, deadline).await?;
                    let (value, prepared) = evidence::prepare(capture, &query, &tab, epoch)?;
                    prepared_evidence = Some(prepared);
                    Ok(value)
                }
                "browser_inspect" => {
                    if params["action_kind"] == "attach_file" && !self.settings.uploads {
                        return Err(Failure::new("browser_upload_disabled"));
                    }
                    let reference = session.reference(params["ref"].as_str().unwrap(), &tab)?;
                    let kind = serde_json::from_value(params["action_kind"].clone())
                        .map_err(|_| Failure::new("browser_invalid_params"))?;
                    let diagnostic = page.diagnose(reference, kind, deadline).await?;
                    let mut value =
                        serde_json::to_value(diagnostic).map_err(|_| sem::types::decode())?;
                    value["tab_id"] = port.tab_id()?.into();
                    Ok(value)
                }
                "browser_screenshot" => {
                    session.visual_frame = None;
                    *slot.last_visual_frame.lock().unwrap() = None;
                    let (value, frame) =
                        visual::Frame::capture(&page, &tab, epoch, deadline).await?;
                    *slot.last_visual_frame.lock().unwrap() = value["frame_id"]
                        .as_str()
                        .map(|fid| (tab.clone(), fid.to_owned()));
                    session.visual_frame = frame;
                    Ok(value)
                }
                "browser_act" => {
                    if params["action"]["kind"] == "hover_submit_icon" {
                        let capture_id = params["action"]["capture_id"]
                            .as_str()
                            .ok_or_else(|| Failure::new("browser_invalid_params"))?;
                        let field_id = params["action"]["field_node_id"]
                            .as_str()
                            .ok_or_else(|| Failure::new("browser_invalid_params"))?;
                        let source_id = params["action"]["source_node_id"]
                            .as_str()
                            .ok_or_else(|| Failure::new("browser_invalid_params"))?;
                        let field = session.evidence.lookup(field_id, &tab, epoch)?;
                        let source = session.evidence.lookup(source_id, &tab, epoch)?;
                        session.clear_references();
                        session.presentation.clear();
                        session.visual_frame.take();
                        *slot.last_visual_frame.lock().unwrap() = None;
                        let capture = session
                            .task_events
                            .as_ref()
                            .filter(|capture| capture.id == capture_id)
                            .ok_or_else(|| Failure::new("browser_capture_unavailable"))?;
                        return capture
                            .hover_submit_icon(&page, &tab, epoch, field, source, deadline)
                            .await;
                    }
                    if let Some(previous) = &mut session.task_events {
                        previous.stop_if_action_owned();
                    }
                    let frame = session.visual_frame.take();
                    *slot.last_visual_frame.lock().unwrap() = None;
                    if matches!(
                        params["action"]["kind"].as_str(),
                        Some("visual_click" | "visual_hover" | "visual_drag")
                    ) {
                        let frame = frame.ok_or_else(|| Failure::new("browser_stale_frame"))?;
                        let carried = (params["after_action_view"] == true
                            && session.reference_tab.as_deref() == Some(tab.as_str())
                            && !session.observed_frames.is_empty())
                        .then(|| {
                            (
                                std::mem::take(&mut session.references),
                                session.frames.clone(),
                                session.observed_frames.clone(),
                            )
                        });
                        session.clear_references();
                        session.carried = carried;
                        return frame
                            .act(&page, &tab, epoch, &params["action"], deadline)
                            .await;
                    }
                    let attachment = if params["action"]["kind"] == "attach_file" {
                        if !self.settings.uploads {
                            return Err(Failure::new("browser_upload_disabled"));
                        }
                        Some(files::Attachment {
                            files: self.files.clone(),
                            owner: files::Owner {
                                principal: principal.clone(),
                                session: id.into(),
                                tab: tab.clone(),
                                origin: String::new(),
                                control: slot.control.clone(),
                            },
                            grant: params["action"]["file_grant_id"].as_str().unwrap().into(),
                            operation: operation_id
                                .ok_or_else(|| Failure::new("browser_invalid_params"))?
                                .into(),
                            epoch,
                        })
                    } else {
                        None
                    };
                    // Keep the new window local until input is acknowledged. On error
                    // or cancellation its Drop invalidates the native subscription.
                    let attempt = submit::Attempt::prepare(
                        &mut session,
                        &page,
                        &tab,
                        epoch,
                        params,
                        deadline,
                    )
                    .await?;
                    let capture = if let Some(options) = params.get("pre_action_diagnostics") {
                        Some(
                            capture::Capture::start(
                                &session, &slot, &port, &tab, epoch, options, deadline, true,
                            )
                            .await?,
                        )
                    } else {
                        None
                    };
                    let mut value = act(
                        &mut session,
                        &page,
                        &port,
                        params,
                        paused,
                        deadline,
                        attachment,
                        capture
                            .as_ref()
                            .filter(|_| attempt.is_some())
                            .map(|c| c.sink.clone()),
                    )
                    .await?;
                    if let Some(mut capture) = capture {
                        if let Some((mut attempt, binding)) = attempt {
                            attempt.acknowledge(&page, &binding, &value, deadline).await;
                            capture.submit = Some(attempt);
                        }
                        value["capture_id"] = json!(capture.id);
                        session.task_events = Some(capture);
                    }
                    Ok(value)
                }
                "browser_wait" => {
                    // Finish polling before the shared exchange deadline so a known
                    // unmet condition can reach Core. Keep short budgets proportional.
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let deadline = deadline - (remaining / 4).min(Duration::from_millis(250));
                    // Preserve evidence bindings for record waits, while dropping action
                    // references and continuation state as for every other wait.
                    if let Some(record) = params.get("record") {
                        session.clear_references();
                        session.presentation.clear();
                        wait_record(&page, &mut session, &tab, epoch, record, deadline).await
                    } else {
                        session.invalidate();
                        let mut retries = 0;
                        let mut sampled = false;
                        // The waiting ends a little before the call does, so the
                        // last look at the page has time to come back.
                        let limit = deadline
                            - Duration::from_millis(300)
                                .min(deadline.saturating_duration_since(Instant::now()) / 2);
                        loop {
                            match sample_wait_condition(&page, params, deadline).await {
                                Ok(Some(result)) => break Ok(result),
                                Ok(None) => {
                                    retries = 0;
                                    sampled = true;
                                }
                                // Reload may replace the execution context during this read.
                                Err(error)
                                    if can_retry_read(
                                        &error,
                                        retries,
                                        deadline.saturating_duration_since(Instant::now()),
                                    ) && page.access(false)?.connected() =>
                                {
                                    retries += 1;
                                    tokio::time::sleep(READ_BACKOFF).await;
                                    continue;
                                }
                                // The last look ran out of time. A look alters nothing,
                                // and the page was seen without the condition before it,
                                // so that is what is told.
                                Err(error)
                                    if sampled
                                        && matches!(
                                            error.code,
                                            "browser_deadline" | "browser_timeout_unknown"
                                        ) =>
                                {
                                    break Err(Failure::new("browser_condition_timeout"));
                                }
                                Err(error) => break Err(error),
                            }
                            if Instant::now() + Duration::from_millis(100) >= limit {
                                break Err(Failure::new("browser_condition_timeout"));
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
                _ => Err(Failure::new("browser_feature_unsupported")),
            }
        }
        .await;
        let result = match result {
            Ok(mut receipt) if wants_view => {
                if slot.control.snapshot() != (epoch, paused) {
                    return Err(Failure::unknown("browser_control_changed"));
                }
                if let Some(fields) = receipt.as_object_mut() {
                    fields.remove("reusable_refs");
                }
                receipt["after_action_view"] = if let Some((references, frames, observed)) =
                    session.carried.take()
                {
                    session.references = references;
                    session.frames = frames;
                    session.observed_frames = observed;
                    session.reference_tab = Some(tab.clone());
                    action_view::sample(&mut session, &page, &port, epoch, deadline, asked).await
                } else {
                    json!({"state":"continue_observing","reason":"view_unavailable_or_changing"})
                };
                receipt["tab_id"] = tab.clone().into();
                Ok(receipt)
            }
            other => other,
        };
        let result = result.map_err(|error| settle_read(operation, error));
        session.carried = None;
        slot.meanings
            .lock()
            .unwrap()
            .keep(&tab, std::mem::take(&mut session.issued));
        *slot.active.lock().unwrap() = session.active.clone();
        if result.as_ref().is_err_and(|e| e.state == "unknown") {
            slot.pause();
            session.invalidate();
        }
        let mut value = result?;
        if slot.control.snapshot() != (epoch, paused) {
            if !wants_view {
                return Err(Failure::unknown("browser_control_changed"));
            }
            // Input had already finished under this epoch before the optional read.
            // Discard that read if control changed while it was in progress.
            session.clear_references();
            value["after_action_view"] =
                json!({"state":"continue_observing","reason":"control_changed"});
        }
        value["session_id"] = id.into();
        value["control_epoch"] = epoch.into();
        value["selection"] = serde_json::to_value(&slot.selection).unwrap();
        if value.get("native_validation").is_some()
            || operation == "browser_evidence"
            || operation == "browser_act" && params.get("pre_action_diagnostics").is_some()
            || operation == "browser_capture"
            || (operation == "browser_wait" && params.get("record").is_some())
        {
            value["tab_id"] = tab.clone().into();
        }
        if operation == "browser_inspect" {
            sem::actionability::check_size(&value)?;
        }
        if let Some(mut prepared) = prepared_evidence {
            evidence::bounded(&mut value, &mut prepared)?;
            if Instant::now() >= deadline {
                return Err(Failure::new("browser_deadline"));
            }
            let state = slot.control.state.lock().unwrap();
            if *state != (epoch, false) {
                return Err(Failure::new("browser_control_changed"));
            }
            session.evidence.publish(prepared);
        }
        if let Some(prepared) = prepared_presentation {
            let retired = {
                let state = slot.control.state.lock().unwrap();
                if *state != (epoch, paused) {
                    return Err(Failure::unknown("browser_control_changed"));
                }
                session.presentation.publish(prepared)?
            };
            drop(retired);
        }
        Ok(value)
    }
    async fn v2_control(
        &self,
        id: &str,
        slot: &Arc<Slot>,
        params: &Value,
        deadline: Instant,
    ) -> Result<Value> {
        let action = params["action"].as_str().unwrap_or("");
        let mut session = if action == "close" {
            slot.stop();
            tokio::time::timeout_at(deadline.into(), slot.session.lock())
                .await
                .map_err(|_| Failure::unknown("browser_input_pending"))?
        } else if action == "pause" {
            slot.lock_for_handoff(deadline).await?
        } else {
            slot.session
                .try_lock()
                .map_err(|_| Failure::unknown("browser_input_pending"))?
        };
        if action != "close" && (session.human.is_some() || slot.closing.load(Ordering::Acquire)) {
            return Err(Failure::new("browser_paused"));
        }
        let pause_epoch = (action == "pause").then(|| slot.coordination.pause());
        *slot.last_visual_frame.lock().unwrap() = None;
        *slot.last_page.lock().unwrap() = None;
        session.invalidate();
        session.touched = Instant::now();
        if action == "close" {
            session.close().await?;
            self.v2_sessions.lock().unwrap().remove(id);
            return Ok(json!({"session_id":id,"state":"closed"}));
        }
        let page = sem::Page::new(slot.port()?);
        match action {
            "resume" => {
                page.resume(
                    params["control_epoch"].as_u64().unwrap_or(0),
                    true,
                    deadline,
                )
                .await?;
            }
            "pause" => {
                page.settled(deadline).await?;
            }
            _ => return Err(Failure::new("browser_feature_unsupported")),
        }
        let (epoch, paused) = slot.control.snapshot();
        if pause_epoch.is_some_and(|expected| (epoch, paused) != (expected, true)) {
            return Err(Failure::new("browser_control_changed"));
        }
        Ok(
            json!({"session_id":id,"control_epoch":epoch,"controller":if paused{"paused"}else{"ai"},"new_observation_required":true}),
        )
    }
    pub(super) fn v2_pause_all(&self, closing: bool) {
        for slot in self.v2_sessions.lock().unwrap().values() {
            if closing {
                slot.stop();
            } else {
                slot.pause();
            }
        }
    }
    pub(super) fn v2_expire_offline(self: &Arc<Self>) {
        let slots: Vec<_> = self
            .v2_sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| (id.clone(), s.clone()))
            .collect();
        for (_, slot) in &slots {
            slot.stop();
        }
        let all = self.v2_sessions.clone();
        tokio::spawn(async move {
            for (id, slot) in slots {
                if slot.session.lock().await.close().await.is_ok() {
                    all.lock().unwrap().remove(&id);
                }
            }
        });
    }
    pub(super) async fn v2_close_all(&self) -> bool {
        let slots: Vec<_> = self
            .v2_sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| (id.clone(), s.clone()))
            .collect();
        let mut stopped = true;
        for (id, slot) in slots {
            slot.stop();
            if slot.session.lock().await.close().await.is_ok() {
                self.v2_sessions.lock().unwrap().remove(&id);
            } else {
                stopped = false;
            }
        }
        stopped
    }
}
async fn observe(
    session: &mut Session,
    page: &sem::Page<native::Port>,
    port: &native::Port,
    params: &Value,
    epoch: u64,
    deadline: Instant,
) -> Result<(Value, Option<presentation::Prepared>)> {
    let frames = page.access(false)?.frames(deadline).await?;
    observe_frames(
        session,
        page,
        port,
        params,
        epoch,
        deadline,
        sem::ReadFrames {
            tree: &frames,
            changed: None,
        },
    )
    .await
}
async fn observe_frames(
    session: &mut Session,
    page: &sem::Page<native::Port>,
    port: &native::Port,
    params: &Value,
    epoch: u64,
    deadline: Instant,
    window: sem::ReadFrames<'_>,
) -> Result<(Value, Option<presentation::Prepared>)> {
    if params.get("presentation").is_none() {
        session.presentation.clear();
    }
    let continuation = if let Some(cursor) = params["cursor"].as_str() {
        let previous = session
            .cursor
            .take()
            .filter(|(id, _, _)| id == cursor)
            .ok_or_else(|| Failure::new("browser_stale_cursor"))?;
        Some((previous.1, previous.2))
    } else {
        None
    };
    let query = if let Some((_, query)) = &continuation {
        query.clone()
    } else {
        let within = params["within"]
            .as_str()
            .map(|id| {
                session
                    .frames
                    .get(id)
                    .copied()
                    .ok_or_else(|| Failure::new("browser_stale_reference"))
            })
            .transpose()?;
        sem::Query {
            filter: match params["filter"].as_str() {
                Some("interactive") => sem::Filter::Interactive,
                Some("viewport") => sem::Filter::Viewport,
                Some("drag_endpoints") => sem::Filter::DragEndpoints,
                Some("text") => sem::Filter::Text,
                _ => sem::Filter::All,
            },
            find: params["find"].as_str().map(str::to_owned),
            within,
            compact: matches!(params["format"].as_str(), Some("compact" | "search")),
            // Set only by the view after an action; public requests cannot carry it.
            changed: params["changed"] == true,
        }
    };
    // A continuation keeps the format of the read it continues.
    let compact = query.compact;
    let max_chars = params["max_chars"].as_u64().unwrap_or(20000) as usize;
    let max_nodes = params["max_nodes"]
        .as_u64()
        .unwrap_or(if compact { 1000 } else { 200 }) as usize;
    let before = window.tree;
    let meta = page
        .access(false)?
        .metadata_for(before.first().ok_or_else(sem::types::stale)?, deadline)
        .await?;
    let mut result = page
        .observe_frames(
            window,
            query.clone(),
            max_nodes,
            max_chars,
            continuation.map(|v| v.0),
            deadline,
        )
        .await?;
    if query.changed {
        session.cursor = None;
    } else {
        session.clear_references();
        session.observed_frames = before.to_vec();
    }
    let mut nodes = Vec::new();
    for row in &mut result.rows {
        let frame = if let Some((id, _)) = session
            .frames
            .iter()
            .find(|(_, context)| **context == row.context)
        {
            id.clone()
        } else {
            let id = token()?;
            session.frames.insert(id.clone(), row.context);
            id
        };
        let facts = &row.facts;
        let entries: Vec<_> = facts.record.entries.iter().map(|entry|json!({"tag":entry.tag,"attributes":entry.attributes,"text":entry.text,"value":entry.value,"checked":entry.checked})).collect();
        let mut node = json!({"role":facts.role,"kind":facts.kind,"tag":facts.tag,"input_type":facts.input_type,"name":facts.name,"name_source":facts.name_source,"name_quality":facts.name_quality,"frame_id":frame,
            "file_input":facts.tag=="input"&&facts.input_type=="file","enabled":facts.enabled,"readonly":facts.readonly,"editable":facts.editable,"sensitive":facts.sensitive,"checked":facts.checked,"in_view":facts.in_view,"record_complete":facts.record.complete,
            "record":{"entries":entries,"complete":facts.record.complete,"limits":facts.record.limits}});
        if let Some(value) = facts.value.as_deref() {
            node["value"] = value.into();
        }
        if let Some(reference) = row.reference.take() {
            let id = if compact {
                compact::reference(&mut session.short_references)?
            } else {
                token()?
            };
            session.references.insert(id.clone(), reference);
            session.issued.push((id.clone(), front::Meaning::of(&node)));
            node["ref"] = id.into();
        }
        nodes.push(node);
    }
    if !same_frames(before, &result.end_frames) {
        session.invalidate();
        return Err(Failure::new("browser_stale_reference"));
    }
    session.reference_tab = Some(port.tab_id()?);
    let mut value = json!({"observation_profile":"semantic_dom_v1","page":meta.public(),
        "coverage":{"complete":result.complete,"changed_during_read":result.changed_during_read,"omitted":result.omitted,"scanned":result.scanned},"content_trust":"untrusted_page"});
    let unscoped = sem::Query {
        compact,
        ..Default::default()
    };
    let overview = (params.get("cursor").is_none()
        && params.get("presentation").is_none()
        && query == unscoped)
        .then(|| {
            overview::build(
                &result.rows,
                &nodes,
                before,
                !result.complete || result.changed_during_read || !result.omitted.is_empty(),
                max_chars,
            )
        });
    // A search is budgeted as a compact read is, so that a page of it holds as
    // many elements, and is given the elements themselves to choose among.
    let search = params["format"] == "search";
    if search {
        value["nodes"] = nodes.into();
    } else if compact {
        // The frames already group the nodes, so the separate overview is left out.
        compact::write(&mut value, &result.rows, &nodes, before);
        compact::trim(&mut value);
    } else {
        if let Some(overview) = overview {
            value["frame_overview"] = overview;
        }
        value["nodes"] = nodes.into();
    }
    value["page"]["tab_id"] = port.tab_id()?.into();
    if let Some(cursor) = result.cursor {
        let id = token()?;
        session.cursor = Some((id.clone(), cursor, query.clone()));
        value["next_cursor"] = id.into();
        // What a caller needs to choose between reading on and searching.
        if let Some([read, total]) = result.progress.filter(|[_, total]| *total > 0) {
            value["coverage"]["read_percent"] = (u64::from(read) * 100 / u64::from(total))
                .clamp(1, 99)
                .into();
        }
    }
    let prepared = if let Some(request) = params.get("presentation") {
        let key = presentation::key(before, &query, &port.tab_id()?, epoch, max_nodes, max_chars)?;
        Some(session.presentation.prepare(
            &mut value,
            &session.frames,
            key,
            request["base_revision"].as_str(),
            Instant::now(),
        )?)
    } else {
        None
    };
    Ok((value, prepared))
}
#[allow(clippy::too_many_arguments)]
async fn act(
    session: &mut Session,
    page: &sem::Page<native::Port>,
    port: &native::Port,
    params: &Value,
    paused: bool,
    deadline: Instant,
    attachment: Option<files::Attachment>,
    submit_window: Option<sem::task_events::Sink>,
) -> Result<Value> {
    let action = &params["action"];
    let kind = action["kind"].as_str().unwrap_or("");
    let tab = port.tab_id()?;
    let reference = action["ref"]
        .as_str()
        .map(|id| session.reference(id, &tab))
        .transpose()?;
    let drag_target = action["target_ref"]
        .as_str()
        .map(|id| session.reference(id, &tab))
        .transpose()?;
    let original_refs = std::mem::take(&mut session.references);
    // Every action retires the references of the observation it used. An
    // action that also asks for a view may get the untouched ones back.
    let carried = (params["after_action_view"] == true
        // Scrolling the document needs no reference and often loads more of the page.
        && (reference.is_some() || kind == "scroll")
        && session.reference_tab.as_deref() == Some(tab.as_str()))
    .then(|| {
        (
            original_refs.clone(),
            session.frames.clone(),
            session.observed_frames.clone(),
        )
    });
    session.clear_references();
    session.carried = carried;
    if let Some(reference) = reference {
        let input = match kind {
            "attach_file" => sem::Action::AttachFile(
                attachment.ok_or_else(|| Failure::new("browser_upload_denied"))?,
            ),
            "click" => {
                let manner = match action["manner"].as_str() {
                    Some("double") => sem::types::Manner::Twice,
                    Some("right") => sem::types::Manner::Other,
                    _ => sem::types::Manner::Once,
                };
                let modifiers = action
                    .get("modifiers")
                    .map(sem::types::Modifiers::parse)
                    .transpose()?
                    .unwrap_or_default();
                if modifiers.is_empty() {
                    match manner {
                        sem::types::Manner::Once => sem::Action::Click,
                        other => sem::Action::ClickAs(other),
                    }
                } else {
                    sem::Action::ClickWith { manner, modifiers }
                }
            }
            "hover" => sem::Action::Hover,
            "drag" => sem::Action::Drag {
                target: drag_target.ok_or_else(|| Failure::new("browser_invalid_params"))?,
            },
            "check" => sem::Action::Check(action["checked"].as_bool().unwrap()),
            "fill" => sem::Action::ReplaceText(action["text"].as_str().unwrap().into()),
            "paste" => sem::Action::Paste {
                text: action["text"].as_str().unwrap().into(),
                html: action["html"].as_str().map(str::to_owned),
            },
            "press" => {
                let key = sem::Key::parse_ai(action["key"].as_str().unwrap())?;
                let modifiers = action
                    .get("modifiers")
                    .map(sem::types::Modifiers::parse)
                    .transpose()?
                    .unwrap_or_default();
                if modifiers.is_empty() {
                    sem::Action::Press(key)
                } else {
                    sem::Action::PressWith { key, modifiers }
                }
            }
            "select" => sem::Action::SetFormValue(action["value"].as_str().unwrap().into()),
            "scroll" => sem::Action::Scroll {
                delta: action["delta_y"]
                    .as_f64()
                    .ok_or_else(|| Failure::new("browser_invalid_params"))?,
            },
            _ => return Err(Failure::new("browser_feature_unsupported")),
        };
        let radio = matches!(input, sem::Action::Click | sem::Action::Check(true))
            .then(|| reference.clone());
        let ack = if action["read_native_validation"] == true || submit_window.is_some() {
            page.act_with_diagnostics(
                reference,
                input,
                action["read_native_validation"] == true,
                action["read_validation_field"] == true,
                submit_window,
                deadline,
            )
            .await?
        } else {
            page.act(reference, input, deadline).await?
        };
        let target = ack.native_validation_target;
        let mut value = serde_json::to_value(ack).map_err(crate::browser::io_error)?;
        if let Some(radio) = radio
            && let Some(submit) = page.reusable_submit(&radio, deadline).await
            && let Some((id, _)) = original_refs.into_iter().find(|(_, r)| *r == submit)
        {
            session.reference_tab = Some(tab.clone());
            session.references.insert(id.clone(), submit);
            value["reusable_refs"] = json!([id]);
        }
        if let Some(target) = target
            && let Ok(id) = session.evidence.publish_target(
                target,
                &tab,
                params["control_epoch"].as_u64().unwrap_or(0),
            )
        {
            value["native_validation"]["node_id"] = id.into();
        }
        if kind == "attach_file" {
            value["file_selected"] = true.into();
            value["file_grant_id"] = action["file_grant_id"].clone();
        }
        return Ok(value);
    }
    match kind {
        "navigate" => {
            let url = action["url"].as_str().unwrap().to_owned();
            page.command(false, false, deadline, move |p| async move {
                p.navigate(&url, deadline).await
            })
            .await?;
            Ok(json!({"navigation_started":true,"business_result_verified":false}))
        }
        "dialog" => {
            let id = action["dialog_id"].as_str().unwrap().to_owned();
            let accept = action["accept"].as_bool().unwrap();
            page.command(paused, true, deadline, move |p| async move {
                p.handle_dialog(&id, accept, deadline).await
            })
            .await?;
            Ok(json!({"input_acknowledged":true,"business_result_verified":false}))
        }
        "new_tab" => {
            session.evidence.clear();
            let id = page
                .command(false, false, deadline, move |p| async move {
                    p.new_tab(deadline).await
                })
                .await?;
            session.active = id.clone();
            Ok(json!({"tab_id":id}))
        }
        "close_tab" => {
            session.evidence.clear();
            page.command(false, false, deadline, move |p| async move {
                p.close_tab(deadline).await
            })
            .await?;
            session.active = port
                .tabs()
                .first()
                .ok_or_else(|| Failure::new("browser_tab_unavailable"))?
                .tab_id
                .clone();
            Ok(json!({"tab_id":session.active}))
        }
        "select_tab" => {
            session.evidence.clear();
            page.command(false, false, deadline, move |p| async move {
                p.activate(deadline).await
            })
            .await?;
            session.active = port.tab_id()?;
            Ok(json!({"tab_id":session.active}))
        }
        "scroll" => {
            let delta = action["delta_y"].as_f64().unwrap();
            page.command(false, false, deadline, move |p| async move {
                let frames = p.frames(deadline).await?;
                let frame = frames.first().ok_or_else(sem::types::stale)?;
                match p
                    .program(
                        frame,
                        sem::program::Program::ScrollViewport { delta },
                        deadline,
                    )
                    .await?
                {
                    sem::program::Output::Applied(Some(true)) => Ok(()),
                    _ => Err(Failure::new("browser_invalid_params")),
                }
            })
            .await?;
            let (_, m) = page.access(false)?.metadata(deadline).await?;
            Ok(
                json!({"scroll_y":m.scroll_y,"input_acknowledged":true,"business_result_verified":false}),
            )
        }
        _ => Err(Failure::new("browser_feature_unsupported")),
    }
}
