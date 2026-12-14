//! Origin (remotes) right-hand panel: remote selector, sync graph
//! (local branch vs `<remote>/<branch>`), Fetch/Pull/Push/Force Push,
//! inline remote add/edit/rename/remove forms, per-repository
//! credential settings and the pinned git identity / remote host.
//!
//! Implementation lives here (not in the 8300-line root module) as an
//! `impl AppView` block plus render helpers; it is a child module of
//! `app`, so it can use the root module's private handlers/helpers.
//! All git work runs through `crate::git::remote` on the background
//! executor via the existing `spawn_bg` pattern with repo-generation
//! guards, exactly like the other panels.

use super::{AppView, entity_handler, finish_button, menu_button};
use crate::app::state::{OriginForm, OriginOpKind};
use crate::git::remote::{
    ForcePushPlan, RemoteCredentialPreference, SessionCredential, SyncCommit, SyncStateKind,
};
use crate::theme;
use crate::widgets::text_field::TextFieldView;
use gpui::{
    AnyElement, App, Context, Entity, PromptLevel, Stateful, Window, WindowHandle, div, prelude::*,
    px, svg,
};
use std::path::PathBuf;

/// Prefix tagging background error strings that represent an
/// authentication failure (the typed `AuthRequiredError` cannot cross
/// the `Result<T, String>` spawn_bg boundary).
const AUTH_REQUIRED_PREFIX: &str = "AUTH_REQUIRED::";

/// Text editors owned by the Origin panel. Entities persist across
/// re-renders so caret/focus survive; values are read at submit time.
/// The password field is masked and its text is never synced into
/// long-lived model state beyond the session-only slot.
pub struct OriginInputs {
    pub remote_name: Entity<TextFieldView>,
    pub remote_url: Entity<TextFieldView>,
    pub remote_push_url: Entity<TextFieldView>,
    pub rename_name: Entity<TextFieldView>,
    pub cred_username: Entity<TextFieldView>,
    pub cred_password: Entity<TextFieldView>,
    pub cred_ssh_key: Entity<TextFieldView>,
}

impl OriginInputs {
    pub fn new(cx: &mut Context<AppView>) -> Self {
        Self {
            remote_name: cx.new(|cx| TextFieldView::new(cx, "Remote name (e.g. origin)")),
            remote_url: cx.new(|cx| TextFieldView::new(cx, "Fetch URL")),
            remote_push_url: cx
                .new(|cx| TextFieldView::new(cx, "Push URL (optional, overrides fetch URL)")),
            rename_name: cx.new(|cx| TextFieldView::new(cx, "New remote name")),
            cred_username: cx.new(|cx| TextFieldView::new(cx, "Username (optional)")),
            cred_password: cx.new(|cx| {
                TextFieldView::new_masked(cx, "Password or token (session only, never saved)")
            }),
            cred_ssh_key: cx.new(|cx| TextFieldView::new(cx, "SSH private key path (optional)")),
        }
    }

    fn set(&self, entity: &Entity<TextFieldView>, text: &str, cx: &mut Context<AppView>) {
        entity.update(cx, |input, cx| input.set_text(text, cx));
    }

    pub fn clear_password(&self, cx: &mut Context<AppView>) {
        self.set(&self.cred_password, "", cx);
    }

    /// Clear every Origin editor (repository switch). Session secrets
    /// in the model are cleared by the caller alongside this.
    pub fn clear_all(&self, cx: &mut Context<AppView>) {
        self.set(&self.remote_name, "", cx);
        self.set(&self.remote_url, "", cx);
        self.set(&self.remote_push_url, "", cx);
        self.set(&self.rename_name, "", cx);
        self.set(&self.cred_username, "", cx);
        self.clear_password(cx);
        self.set(&self.cred_ssh_key, "", cx);
    }

    pub fn text_of(&self, entity: &Entity<TextFieldView>, cx: &App) -> String {
        entity.read(cx).state().text().to_string()
    }
}

fn origin_error_string(err: anyhow::Error, secrets: &[String]) -> String {
    let redacted = crate::git::remote::redact_text(
        &format!("{err:#}"),
        &secrets.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    if crate::git::remote::is_auth_required(&err) {
        format!("{AUTH_REQUIRED_PREFIX}{redacted}")
    } else {
        redacted
    }
}

fn is_auth_error(message: &str) -> (bool, String) {
    match message.strip_prefix(AUTH_REQUIRED_PREFIX) {
        Some(rest) => (true, rest.to_string()),
        None => (false, message.to_string()),
    }
}

impl AppView {
    // -- Credential preferences (non-secrets only, 0600 store) --------------

    fn origin_preference(&self) -> Option<RemoteCredentialPreference> {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        let remote = self.state.origin.selected_remote.as_ref()?;
        self.remote_credentials
            .iter()
            .find(|pref| pref.repo == repo && pref.remote == *remote)
            .cloned()
    }

    fn upsert_origin_preference(
        &mut self,
        pref: RemoteCredentialPreference,
        cx: &mut Context<Self>,
    ) {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        self.remote_credentials
            .retain(|p| !(p.repo == pref.repo && p.remote == pref.remote.clone()));
        let _ = &repo;
        self.remote_credentials.push(pref);
        self.persist_repositories(cx, true);
    }

    fn remove_origin_preference(&mut self, remote: &str, cx: &mut Context<Self>) {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        self.remote_credentials
            .retain(|p| !(p.repo == repo && p.remote == remote));
        self.persist_repositories(cx, true);
    }

    /// Session credentials collected from the panel fields right now.
    /// The password is read from the masked entity at action time and
    /// held only in session state (never persisted, never logged).
    fn origin_session_credential(&mut self, cx: &mut Context<Self>) -> Option<SessionCredential> {
        let inputs = &self.origin_inputs;
        let username = inputs.text_of(&inputs.cred_username, cx).trim().to_string();
        let password = inputs.text_of(&inputs.cred_password, cx);
        let ssh_key = inputs.text_of(&inputs.cred_ssh_key, cx).trim().to_string();
        let pref = self.origin_preference();
        if !password.is_empty() {
            self.state.origin.session_password = Some(password.clone());
        }
        if !username.is_empty() {
            self.state.origin.session_username = Some(username.clone());
        }
        let credential = SessionCredential {
            username: (!username.is_empty())
                .then_some(username)
                .or_else(|| self.state.origin.session_username.clone())
                .or_else(|| pref.as_ref().and_then(|p| p.username.clone())),
            password: (!password.is_empty())
                .then_some(password)
                .or_else(|| self.state.origin.session_password.clone()),
            ssh_key_path: (!ssh_key.is_empty())
                .then(|| PathBuf::from(&ssh_key))
                .or_else(|| {
                    pref.as_ref()
                        .and_then(|p| p.ssh_key_path.clone())
                        .map(PathBuf::from)
                }),
        };
        if credential.password.is_some()
            || credential.username.is_some()
            || credential.ssh_key_path.is_some()
        {
            Some(credential)
        } else {
            None
        }
    }

    fn origin_session_password_present(&self, cx: &App) -> bool {
        !self
            .origin_inputs
            .text_of(&self.origin_inputs.cred_password, cx)
            .is_empty()
            || self
                .state
                .origin
                .session_password
                .as_ref()
                .is_some_and(|p| !p.is_empty())
    }

    /// URL a remote operation would authenticate against.
    fn origin_op_url(&self, push: bool) -> Option<String> {
        let info = self.state.origin.selected_info()?;
        if push {
            info.push_url.clone().or_else(|| info.url.clone())
        } else {
            info.url.clone()
        }
    }

    /// Whether interactive credentials must be collected before the
    /// background task starts: HTTPS without a credential helper and
    /// without a session secret. SSH tries agent/default keys first
    /// and only prompts after an authentication failure.
    fn origin_needs_prompt(&self, cx: &App, push: bool) -> bool {
        let Some(url) = self.origin_op_url(push) else {
            return false;
        };
        if self.origin_session_password_present(cx) {
            return false;
        }
        crate::git::remote::is_https_url(&url) && !self.state.origin.has_credential_helper
    }

    fn clear_origin_password(&mut self, cx: &mut Context<Self>) {
        self.origin_inputs.clear_password(cx);
        self.state.origin.clear_session_credentials();
    }

    // -- Selection ------------------------------------------------------------

    /// Select a remote and load its saved credential preferences into
    /// the fields (password is never saved, so it stays cleared).
    pub(crate) fn select_origin_remote(&mut self, name: String, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() {
            return;
        }
        self.state.origin.selected_remote = Some(name);
        self.state.origin.form = OriginForm::None;
        self.state.origin.pending_op = None;
        self.state.origin.auth_reprompted = false;
        self.state.origin.error = None;
        self.clear_origin_password(cx);
        self.state.origin.session_username = None;
        let pref = self.origin_preference();
        let username = pref
            .as_ref()
            .and_then(|p| p.username.clone())
            .unwrap_or_default();
        let ssh_key = pref
            .as_ref()
            .and_then(|p| p.ssh_key_path.clone())
            .unwrap_or_default();
        self.origin_inputs
            .set(&self.origin_inputs.cred_username, &username, cx);
        self.origin_inputs
            .set(&self.origin_inputs.cred_ssh_key, &ssh_key, cx);
        self.state.origin.credential_ssh_key = ssh_key;
        cx.notify();
        self.refresh_status(cx, false);
    }

    // -- Fetch / Pull / Push -----------------------------------------------------

    fn request_origin_op(&mut self, kind: OriginOpKind, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.origin.selected_info().is_none() {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        }
        // A fresh user action may use its one auth re-prompt.
        self.state.origin.auth_reprompted = false;
        let push = matches!(kind, OriginOpKind::Push | OriginOpKind::ForcePush);
        if self.origin_needs_prompt(cx, push) {
            self.state.origin.pending_op = Some(kind);
            self.state.origin.form = OriginForm::Credentials;
            self.show_info(
                format!(
                    "{} needs credentials. Enter them below; they are kept for this session only.",
                    kind.label()
                ),
                cx,
            );
            cx.notify();
            return;
        }
        self.execute_origin_op(kind, None, cx);
    }

    fn execute_origin_op(
        &mut self,
        kind: OriginOpKind,
        force_plan: Option<ForcePushPlan>,
        cx: &mut Context<Self>,
    ) {
        if self.state.origin.op_running.is_some() {
            return;
        }
        let Some(remote_name) = self.state.origin.selected_remote.clone() else {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        };
        let repo_path = self.state.repo_path.clone();
        let session = self.origin_session_credential(cx);
        let pref = self.origin_preference();
        let secrets: Vec<String> = session
            .as_ref()
            .and_then(|s| s.password.clone())
            .filter(|p| !p.is_empty())
            .into_iter()
            .collect();
        let generation = self.repo_gen;
        self.state.origin.op_running = Some(kind);
        self.state.origin.error = None;
        self.state.clear_toast();
        self.begin_busy(cx);
        let expected_tip = force_plan.as_ref().map(|plan| plan.remote_tip.clone());
        match kind {
            OriginOpKind::Fetch => {
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::fetch_remote(&repo_path, &remote_name, session, pref)
                            .map(|()| format!("Fetched from {remote_name}."))
                            .map_err(|e| origin_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_origin_op_finished(kind, generation, result, cx);
                    },
                );
            }
            OriginOpKind::Pull => {
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::pull_remote(&repo_path, &remote_name, session, pref)
                            .map(|o| o.message)
                            .map_err(|e| origin_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_origin_op_finished(kind, generation, result, cx);
                    },
                );
            }
            OriginOpKind::Push => {
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::push_remote(
                            &repo_path,
                            &remote_name,
                            session,
                            pref,
                            false,
                            None,
                        )
                        .map(|o| {
                            if o.set_upstream {
                                format!(
                                    "Pushed {} to {}. Upstream set to {}/{}.",
                                    o.branch, o.remote_name, o.remote_name, o.branch
                                )
                            } else {
                                format!("Pushed {} to {}.", o.branch, o.remote_name)
                            }
                        })
                        .map_err(|e| origin_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_origin_op_finished(kind, generation, result, cx);
                    },
                );
            }
            OriginOpKind::ForcePush => {
                let Some(_plan) = force_plan else {
                    self.state.origin.op_running = None;
                    self.state.clear_busy();
                    return;
                };
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::push_remote(
                            &repo_path,
                            &remote_name,
                            session,
                            pref,
                            true,
                            expected_tip,
                        )
                        .map(|o| format!("Force pushed {} to {}.", o.branch, o.remote_name))
                        .map_err(|e| origin_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_origin_op_finished(kind, generation, result, cx);
                    },
                );
            }
        }
    }

    fn apply_origin_op_finished(
        &mut self,
        kind: OriginOpKind,
        generation: u64,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.repo_gen {
            log::debug!("dropping stale origin operation result");
            return;
        }
        self.state.origin.op_running = None;
        self.state.clear_busy();
        match result {
            Ok(message) => {
                self.state.origin.pending_op = None;
                self.state.origin.auth_reprompted = false;
                self.state.origin.error = None;
                if self.state.origin.form == OriginForm::Credentials {
                    self.state.origin.form = OriginForm::None;
                }
                self.show_success(message, cx);
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.handle_origin_failure(kind, message, cx),
        }
        cx.notify();
    }

    /// Authentication failures get exactly one interactive re-prompt:
    /// the session secret is cleared, the credential form opens with
    /// the operation still pending, and a second failure is a plain
    /// error. Successful operations reset the budget.
    fn handle_origin_failure(
        &mut self,
        kind: OriginOpKind,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let (auth, clean) = is_auth_error(&message);
        if auth && !self.state.origin.auth_reprompted {
            self.state.origin.auth_reprompted = true;
            self.state.origin.pending_op = Some(kind);
            self.state.origin.form = OriginForm::Credentials;
            self.state.origin.error = None;
            self.clear_origin_password(cx);
            self.show_info(
                "Authentication failed. Enter credentials below and continue; \
                 they are kept for this session only."
                    .to_string(),
                cx,
            );
            cx.notify();
            return;
        }
        self.state.origin.pending_op = None;
        self.state.origin.auth_reprompted = false;
        self.state.origin.error = Some(clean.clone());
        self.show_error(clean, cx);
    }

    /// Credential prompt "Continue": collect the session secret on the
    /// foreground thread first, then start the pending operation.
    pub(crate) fn resume_pending_origin_op(
        &mut self,
        window_handle: Option<WindowHandle<AppView>>,
        cx: &mut Context<Self>,
    ) {
        let Some(kind) = self.state.origin.pending_op.take() else {
            return;
        };
        self.state.origin.form = OriginForm::None;
        // Materialize the session credential now (before any bg task).
        let _ = self.origin_session_credential(cx);
        match kind {
            OriginOpKind::ForcePush => {
                self.request_force_push(window_handle, cx, false);
            }
            other => self.execute_origin_op(other, None, cx),
        }
    }

    pub(crate) fn cancel_pending_origin_op(&mut self, cx: &mut Context<Self>) {
        self.state.origin.pending_op = None;
        self.state.origin.auth_reprompted = false;
        self.state.origin.form = OriginForm::None;
        self.clear_origin_password(cx);
        cx.notify();
    }

    // -- Force push -------------------------------------------------------------

    /// Fetch first, then confirm modally with the exact refspec and
    /// the remote tip it was prepared against. The push itself
    /// re-fetches and re-verifies the lease before sending anything.
    pub(crate) fn request_force_push(
        &mut self,
        window_handle: Option<WindowHandle<AppView>>,
        cx: &mut Context<Self>,
        fresh_action: bool,
    ) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.origin.selected_info().is_none() {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        }
        if fresh_action {
            self.state.origin.auth_reprompted = false;
        }
        if self.origin_needs_prompt(cx, true) {
            self.state.origin.pending_op = Some(OriginOpKind::ForcePush);
            self.state.origin.form = OriginForm::Credentials;
            self.show_info(
                "Force Push needs credentials. Enter them below; they are kept for this session only."
                    .to_string(),
                cx,
            );
            cx.notify();
            return;
        }
        let Some(remote_name) = self.state.origin.selected_remote.clone() else {
            return;
        };
        let repo_path = self.state.repo_path.clone();
        let session = self.origin_session_credential(cx);
        let pref = self.origin_preference();
        let secrets: Vec<String> = session
            .as_ref()
            .and_then(|s| s.password.clone())
            .filter(|p| !p.is_empty())
            .into_iter()
            .collect();
        let generation = self.repo_gen;
        self.state.origin.op_running = Some(OriginOpKind::ForcePush);
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_bg(
            cx,
            move || {
                crate::git::remote::prepare_force_push(&repo_path, &remote_name, session, pref)
                    .map_err(|e| origin_error_string(e, &secrets))
            },
            move |view, result, cx| {
                if generation != view.repo_gen {
                    log::debug!("dropping stale force-push preparation");
                    return;
                }
                view.state.origin.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(plan) => match window_handle {
                        Some(handle) => {
                            let shown = handle.update(cx, |view, window, cx| {
                                view.show_force_push_prompt(plan, window, cx);
                            });
                            if shown.is_err() {
                                log::warn!("force-push prompt window is gone");
                            }
                        }
                        None => {
                            log::warn!("force-push confirmation has no window to prompt from");
                        }
                    },
                    Err(message) => {
                        view.handle_origin_failure(OriginOpKind::ForcePush, message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    fn show_force_push_prompt(
        &mut self,
        plan: ForcePushPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tip_text = plan.remote_tip.as_deref().map_or(
            "none (branch does not exist on the remote yet)".to_string(),
            |tip| tip.to_string(),
        );
        let detail = format!(
            "Refspec: {}\nLocal commit: {}\nRemote tip at confirmation: {}\n\
             FGCommit fetches again before pushing and aborts if the remote tip has moved.",
            plan.refspec, plan.local_oid, tip_text
        );
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Force push {} to {}?", plan.branch, plan.remote_name),
            Some(&detail),
            &["Cancel", "Force push"],
            cx,
            move |view, answer, cx| {
                if answer == 1 {
                    view.execute_origin_op(OriginOpKind::ForcePush, Some(plan), cx);
                }
            },
        );
    }

    // -- Remote add / edit / rename / remove ------------------------------------

    pub(crate) fn open_add_remote_form(&mut self, cx: &mut Context<Self>) {
        self.state.origin.form = OriginForm::AddRemote;
        self.state.origin.error = None;
        self.origin_inputs
            .set(&self.origin_inputs.remote_name, "", cx);
        self.origin_inputs
            .set(&self.origin_inputs.remote_url, "", cx);
        self.origin_inputs
            .set(&self.origin_inputs.remote_push_url, "", cx);
        self.pending_focus = Some(self.origin_inputs.remote_name.clone());
        cx.notify();
    }

    pub(crate) fn open_edit_remote_form(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.state.origin.selected_info().cloned() else {
            return;
        };
        self.state.origin.form = OriginForm::EditRemote;
        self.state.origin.error = None;
        self.origin_inputs.set(
            &self.origin_inputs.remote_url,
            info.url.as_deref().unwrap_or(""),
            cx,
        );
        self.origin_inputs.set(
            &self.origin_inputs.remote_push_url,
            info.push_url.as_deref().unwrap_or(""),
            cx,
        );
        self.pending_focus = Some(self.origin_inputs.remote_url.clone());
        cx.notify();
    }

    pub(crate) fn open_rename_remote_form(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.state.origin.selected_remote.clone() else {
            return;
        };
        self.state.origin.form = OriginForm::RenameRemote;
        self.state.origin.error = None;
        self.origin_inputs
            .set(&self.origin_inputs.rename_name, &name, cx);
        self.pending_focus = Some(self.origin_inputs.rename_name.clone());
        cx.notify();
    }

    pub(crate) fn close_origin_form(&mut self, cx: &mut Context<Self>) {
        self.state.origin.form = OriginForm::None;
        cx.notify();
    }

    pub(crate) fn submit_add_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        let name = self
            .origin_inputs
            .text_of(&self.origin_inputs.remote_name, cx)
            .trim()
            .to_string();
        let url = self
            .origin_inputs
            .text_of(&self.origin_inputs.remote_url, cx)
            .trim()
            .to_string();
        let push_url = self
            .origin_inputs
            .text_of(&self.origin_inputs.remote_push_url, cx)
            .trim()
            .to_string();
        if name.is_empty() || url.is_empty() {
            self.show_error("Remote name and fetch URL are required.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        self.state.origin.op_running = Some(OriginOpKind::Fetch);
        self.begin_busy(cx);
        self.spawn_bg(
            cx,
            move || {
                let push = (!push_url.is_empty()).then_some(push_url.as_str());
                crate::git::remote::add_remote(&repo_path, &name, &url, push)
                    .map(|info| info.name)
                    .map_err(|e| crate::git::remote::redact_text(&format!("{e:#}"), &[]))
            },
            move |view, result, cx| {
                if generation != view.repo_gen {
                    return;
                }
                view.state.origin.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(new_name) => {
                        view.state.origin.form = OriginForm::None;
                        view.state.origin.selected_remote = Some(new_name.clone());
                        view.show_success(format!("Added remote \"{new_name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.origin.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn submit_edit_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(old_name) = self.state.origin.selected_remote.clone() else {
            return;
        };
        let url = self
            .origin_inputs
            .text_of(&self.origin_inputs.remote_url, cx)
            .trim()
            .to_string();
        let push_url = self
            .origin_inputs
            .text_of(&self.origin_inputs.remote_push_url, cx)
            .trim()
            .to_string();
        if url.is_empty() {
            self.show_error("Fetch URL is required.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        self.state.origin.op_running = Some(OriginOpKind::Fetch);
        self.begin_busy(cx);
        self.spawn_bg(
            cx,
            move || {
                let push = (!push_url.is_empty()).then_some(push_url.as_str());
                crate::git::remote::update_remote(&repo_path, &old_name, None, &url, push)
                    .map(|info| info.name)
                    .map_err(|e| crate::git::remote::redact_text(&format!("{e:#}"), &[]))
            },
            move |view, result, cx| {
                if generation != view.repo_gen {
                    return;
                }
                view.state.origin.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(name) => {
                        view.state.origin.form = OriginForm::None;
                        view.show_success(format!("Updated remote \"{name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.origin.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn submit_rename_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(old_name) = self.state.origin.selected_remote.clone() else {
            return;
        };
        let new_name = self
            .origin_inputs
            .text_of(&self.origin_inputs.rename_name, cx)
            .trim()
            .to_string();
        if new_name.is_empty() || new_name == old_name {
            self.show_error("Enter a new remote name.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let old_for_apply = old_name.clone();
        self.state.origin.op_running = Some(OriginOpKind::Fetch);
        self.begin_busy(cx);
        self.spawn_bg(
            cx,
            move || {
                crate::git::remote::rename_remote(&repo_path, &old_name, &new_name)
                    .map(|info| info.name)
                    .map_err(|e| crate::git::remote::redact_text(&format!("{e:#}"), &[]))
            },
            move |view, result, cx| {
                if generation != view.repo_gen {
                    return;
                }
                view.state.origin.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(name) => {
                        view.state.origin.form = OriginForm::None;
                        if view.state.origin.selected_remote.as_deref()
                            == Some(old_for_apply.as_str())
                        {
                            view.state.origin.selected_remote = Some(name.clone());
                        }
                        view.rename_origin_preference(&old_for_apply, &name, cx);
                        view.show_success(format!("Renamed remote to \"{name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.origin.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    fn rename_origin_preference(&mut self, old_name: &str, new_name: &str, cx: &mut Context<Self>) {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        let mut changed = false;
        for pref in &mut self.remote_credentials {
            if pref.repo == repo && pref.remote == old_name {
                pref.remote = new_name.to_string();
                changed = true;
            }
        }
        if changed {
            self.persist_repositories(cx, true);
        }
    }

    pub(crate) fn remove_selected_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.origin.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(name) = self.state.origin.selected_remote.clone() else {
            return;
        };
        let detail = format!(
            "Remote \"{name}\" and its remote-tracking branches will be removed from this repository. \
             Commits already fetched stay in the local object store."
        );
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Remove remote \"{name}\"?"),
            Some(&detail),
            &["Cancel", "Remove remote"],
            cx,
            move |view, answer, cx| {
                if answer != 1 {
                    return;
                }
                let repo_path = view.state.repo_path.clone();
                let generation = view.repo_gen;
                let removed = name.clone();
                let removed_bg = removed.clone();
                view.state.origin.op_running = Some(OriginOpKind::Fetch);
                view.begin_busy(cx);
                view.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::remove_remote(&repo_path, &removed_bg)
                            .map_err(|e| crate::git::remote::redact_text(&format!("{e:#}"), &[]))
                    },
                    move |view, result, cx| {
                        if generation != view.repo_gen {
                            return;
                        }
                        view.state.origin.op_running = None;
                        view.state.clear_busy();
                        match result {
                            Ok(()) => {
                                view.state.origin.form = OriginForm::None;
                                if view.state.origin.selected_remote.as_deref()
                                    == Some(removed.as_str())
                                {
                                    view.state.origin.selected_remote = None;
                                }
                                view.remove_origin_preference(&removed, cx);
                                view.show_success(format!("Removed remote \"{removed}\"."), cx);
                                view.refresh_status(cx, false);
                                view.load_history(cx, false);
                            }
                            Err(message) => {
                                view.state.origin.error = Some(message.clone());
                                view.show_error(message, cx);
                            }
                        }
                        cx.notify();
                    },
                );
            },
        );
    }

    // -- Credential settings ---------------------------------------------------

    pub(crate) fn save_credential_settings(&mut self, cx: &mut Context<Self>) {
        let Some(remote) = self.state.origin.selected_remote.clone() else {
            self.show_error("Select a remote first.".to_string(), cx);
            return;
        };
        let username = self
            .origin_inputs
            .text_of(&self.origin_inputs.cred_username, cx)
            .trim()
            .to_string();
        let ssh_key = self
            .origin_inputs
            .text_of(&self.origin_inputs.cred_ssh_key, cx)
            .trim()
            .to_string();
        let url = self.origin_op_url(false).unwrap_or_default();
        let auth_kind = if !ssh_key.is_empty() {
            "ssh-key"
        } else if crate::git::remote::is_ssh_url(&url) {
            "ssh-agent"
        } else if self.state.origin.has_credential_helper {
            "credential-helper"
        } else if !username.is_empty() || self.origin_session_password_present(cx) {
            "password"
        } else {
            "none"
        }
        .to_string();
        let pref = RemoteCredentialPreference {
            repo: self.state.repo_path.to_string_lossy().into_owned(),
            remote,
            username: (!username.is_empty()).then_some(username),
            auth_kind,
            ssh_key_path: (!ssh_key.is_empty()).then_some(ssh_key),
        };
        self.upsert_origin_preference(pref, cx);
        self.show_success(
            "Credential settings saved. Passwords are never saved.".to_string(),
            cx,
        );
    }

    pub(crate) fn clear_credential_settings(&mut self, cx: &mut Context<Self>) {
        let Some(remote) = self.state.origin.selected_remote.clone() else {
            return;
        };
        self.remove_origin_preference(&remote, cx);
        self.origin_inputs
            .set(&self.origin_inputs.cred_username, "", cx);
        self.origin_inputs
            .set(&self.origin_inputs.cred_ssh_key, "", cx);
        self.state.origin.credential_ssh_key.clear();
        self.clear_origin_password(cx);
        self.state.origin.session_username = None;
        self.show_success("Saved credential settings cleared.".to_string(), cx);
        cx.notify();
    }

    /// Clear all Origin editor text and session credentials (called on
    /// repository switch alongside the model reset).
    pub(crate) fn reset_origin_inputs(&mut self, cx: &mut Context<Self>) {
        self.origin_inputs.clear_all(cx);
    }

    // -- Rendering ------------------------------------------------------------

    pub(crate) fn render_origin_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.origin_open() {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let origin = &self.state.origin;
        let op_running = origin.op_running;
        let busy = op_running.is_some() || self.state.busy;
        let selected = origin.selected_info().cloned();
        let sync = origin.sync.clone();
        let detached_or_unborn = matches!(
            sync.as_ref().map(|s| s.state),
            Some(SyncStateKind::Detached) | Some(SyncStateKind::Unborn)
        );
        let has_remote = selected.is_some();
        let actions_disabled = busy || !has_remote;
        let branch_actions_disabled = actions_disabled || detached_or_unborn;

        // Remote selector -------------------------------------------------
        let mut selector = div().flex().flex_col().gap_1();
        if origin.remotes.is_empty() {
            selector = selector.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No remotes configured. Add one to fetch, pull and push."),
            );
        } else {
            for (index, remote) in origin.remotes.iter().enumerate() {
                let is_selected = origin.selected_remote.as_deref() == Some(remote.name.as_str());
                let name = remote.name.clone();
                let row = div()
                    .id(("origin-remote", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_BUTTON))
                    .bg(if is_selected {
                        theme::accent_badge_tint()
                    } else {
                        theme::soft_button_color(false, false, false)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        theme::accent()
                    } else {
                        theme::border_color()
                    })
                    .text_color(if is_selected {
                        theme::text_primary()
                    } else {
                        theme::text_muted()
                    })
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .child(remote.name.clone());
                let row = finish_button(
                    row,
                    busy,
                    theme::accent_badge_tint(),
                    theme::hunk_background(),
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.select_origin_remote(name.clone(), cx);
                    }),
                );
                selector = selector.child(row);
            }
        }

        // Selected remote details ---------------------------------------
        let mut details = div().flex().flex_col().gap_1();
        if let Some(info) = &selected {
            let url_text = info
                .url
                .as_deref()
                .map(crate::git::remote::redact_url)
                .unwrap_or_else(|| "(no fetch URL)".to_string());
            details = details.child(sync_detail_row("Fetch URL", &url_text));
            if let Some(push) = info.push_url.as_deref() {
                details = details.child(sync_detail_row(
                    "Push URL",
                    &crate::git::remote::redact_url(push),
                ));
            }
        }

        // Action buttons --------------------------------------------------
        let running_label = op_running.map(|op| format!("{}…", op.label()));
        let buttons = div()
            .flex()
            .flex_row()
            .gap_1()
            .flex_wrap()
            .child(menu_button(
                "origin-fetch",
                "Fetch".to_string(),
                actions_disabled,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.request_origin_op(OriginOpKind::Fetch, cx);
                }),
            ))
            .child(menu_button(
                "origin-pull",
                "Pull".to_string(),
                branch_actions_disabled,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.request_origin_op(OriginOpKind::Pull, cx);
                }),
            ))
            .child(menu_button(
                "origin-push",
                "Push".to_string(),
                branch_actions_disabled,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.request_origin_op(OriginOpKind::Push, cx);
                }),
            ))
            .child(menu_button_if_enabled(
                "origin-force-push",
                "Force Push".to_string(),
                branch_actions_disabled,
                entity.clone(),
            ));

        // Sync graph --------------------------------------------------------
        let graph_element = render_sync_graph(sync.as_ref(), origin.selected_remote.as_deref());

        // Remote management buttons --------------------------------------
        let manage = div()
            .flex()
            .flex_row()
            .gap_1()
            .flex_wrap()
            .child(menu_button(
                "origin-add-remote",
                "Add remote".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.open_add_remote_form(cx);
                }),
            ))
            .child(menu_button(
                "origin-edit-remote",
                "Edit".to_string(),
                actions_disabled,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.open_edit_remote_form(cx);
                }),
            ))
            .child(menu_button(
                "origin-rename-remote",
                "Rename".to_string(),
                actions_disabled,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.open_rename_remote_form(cx);
                }),
            ))
            .child(menu_button(
                "origin-remove-remote",
                "Remove".to_string(),
                actions_disabled,
                true,
                entity_handler(entity.clone(), |view, _ev, window, cx| {
                    view.remove_selected_remote(window, cx);
                }),
            ));

        // Inline forms -------------------------------------------------------
        let forms = render_origin_forms(self, cx, &entity);

        // Credentials ---------------------------------------------------------
        let pref = self.origin_preference();
        let selected_url = selected
            .as_ref()
            .and_then(|info| info.url.clone())
            .unwrap_or_default();
        let auth_label = crate::git::remote::auth_kind_label(
            &selected_url,
            origin.has_credential_helper,
            pref.as_ref(),
        );
        let prompt_banner = if origin.pending_op.is_some() && origin.form == OriginForm::Credentials
        {
            let kind = origin
                .pending_op
                .map(|op| op.label())
                .unwrap_or("operation");
            div()
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .p_2()
                .rounded(px(theme::RADIUS_BUTTON))
                .bg(theme::hunk_background())
                .border_1()
                .border_color(theme::accent())
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_primary())
                        .child(format!(
                            "Credentials required to {kind}. They stay in memory for this session only."
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(menu_button(
                            "origin-cred-continue",
                            "Continue".to_string(),
                            busy,
                            false,
                            entity_handler(entity.clone(), |view, _ev, window, cx| {
                                let handle = window_handle_of(window);
                                view.resume_pending_origin_op(handle, cx);
                            }),
                        ))
                        .child(menu_button(
                            "origin-cred-cancel",
                            "Cancel".to_string(),
                            false,
                            false,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.cancel_pending_origin_op(cx);
                            }),
                        )),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };
        let credentials = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(prompt_banner)
            .child(sync_detail_row("Authentication", auth_label))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field_label("Username"))
                    .child(self.origin_inputs.cred_username.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field_label("Password or token (session only)"))
                    .child(self.origin_inputs.cred_password.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field_label("SSH key path"))
                    .child(self.origin_inputs.cred_ssh_key.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .child(menu_button(
                        "origin-cred-save",
                        "Save settings".to_string(),
                        !has_remote || busy,
                        false,
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.save_credential_settings(cx);
                        }),
                    ))
                    .child(menu_button(
                        "origin-cred-clear",
                        "Clear saved".to_string(),
                        !has_remote || busy,
                        false,
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.clear_credential_settings(cx);
                        }),
                    )),
            );

        // Pinned bottom: identity + remote host/user ------------------------
        let (host, user) = selected
            .as_ref()
            .and_then(|info| info.url.as_deref())
            .map(crate::git::remote::parse_remote_host_user)
            .unwrap_or((None, None));
        let identity_name = origin
            .identity
            .name
            .clone()
            .unwrap_or_else(|| "(not configured)".to_string());
        let identity_email = origin
            .identity
            .email
            .clone()
            .unwrap_or_else(|| "(not configured)".to_string());
        let pinned = div()
            .flex()
            .flex_col()
            .gap_1()
            .border_t_1()
            .border_color(theme::border_color())
            .p_2()
            .child(section_label("Git identity"))
            .child(sync_detail_row("Name", &identity_name))
            .child(sync_detail_row("Email", &identity_email))
            .child(section_label("Remote"))
            .child(sync_detail_row(
                "Host",
                host.as_deref().unwrap_or("(local path)"),
            ))
            .child(sync_detail_row("User", user.as_deref().unwrap_or("—")));

        let error_banner = match &origin.error {
            Some(error) => div()
                .w_full()
                .p_2()
                .rounded(px(theme::RADIUS_BUTTON))
                .bg(theme::toast_colors(crate::app::state::ToastKind::Error).0)
                .border_1()
                .border_color(theme::toast_colors(crate::app::state::ToastKind::Error).1)
                .text_color(theme::text_on_accent())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(error.clone())
                .into_any_element(),
            None => div().into_any_element(),
        };
        let running_banner = match running_label {
            Some(label) => div()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::accent())
                .child(label)
                .into_any_element(),
            None => div().into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .w(px(theme::ORIGIN_SIDEBAR_WIDTH))
            .h_full()
            .min_h_0()
            .border_l_1()
            .border_color(theme::border_color())
            .bg(theme::surface())
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(theme::border_color())
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .text_color(theme::text_primary())
                    .child("Origin"),
            )
            .child(
                div()
                    .id("origin-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .p_2()
                    .overflow_scroll()
                    .track_scroll(&self.origin_scroll)
                    .child(error_banner)
                    .child(running_banner)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(section_label("Remote"))
                            .child(selector)
                            .child(details),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(section_label("Synchronize"))
                            .child(buttons),
                    )
                    .child(graph_element)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(section_label("Manage remote"))
                            .child(manage)
                            .child(forms),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(section_label("Credentials"))
                            .child(credentials),
                    ),
            )
            .child(pinned)
            .into_any_element()
    }
}

fn window_handle_of(window: &mut Window) -> Option<WindowHandle<AppView>> {
    window.window_handle().downcast::<AppView>()
}

/// Danger-styled menu button used for Force Push. The click handler
/// needs the window handle for the modal confirmation that follows
/// the background fetch, so it is wired directly rather than through
/// the shared soft-button finisher (which would double-register).
fn menu_button_if_enabled(
    id: &'static str,
    label: String,
    disabled: bool,
    entity: Entity<AppView>,
) -> Stateful<gpui::Div> {
    menu_button(
        id,
        label,
        disabled,
        true,
        entity_handler(entity, move |view, _ev, window, cx| {
            let handle = window_handle_of(window);
            view.request_force_push(handle, cx, true);
        }),
    )
}

fn section_label(text: &str) -> AnyElement {
    div()
        .text_size(px(theme::TEXT_SIZE_SECTION))
        .text_color(theme::text_muted())
        .child(text.to_string())
        .into_any_element()
}

fn field_label(text: &str) -> AnyElement {
    div()
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .text_color(theme::text_muted())
        .child(text.to_string())
        .into_any_element()
}

fn sync_detail_row(label: &str, value: &str) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .gap_2()
        .w_full()
        .child(
            div()
                .w(px(84.))
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_muted())
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_primary())
                .child(value.to_string()),
        )
        .into_any_element()
}

fn sync_status_text(sync: &crate::git::remote::SyncGraph) -> String {
    match sync.state {
        SyncStateKind::NoRemotes => {
            "No remotes configured. Add a remote to fetch, pull and push.".to_string()
        }
        SyncStateKind::Detached => "Detached HEAD: switch to a branch to synchronize.".to_string(),
        SyncStateKind::Unborn => "Unborn branch: make a first commit to synchronize.".to_string(),
        SyncStateKind::NoRemoteBranch => format!(
            "No remote branch {}/{} yet. Push to create it and set the upstream.",
            sync.remote_name.as_deref().unwrap_or("origin"),
            sync.local_branch.as_deref().unwrap_or("?")
        ),
        SyncStateKind::UpToDate => format!(
            "Up to date with {}/{}.",
            sync.remote_name.as_deref().unwrap_or("origin"),
            sync.local_branch.as_deref().unwrap_or("?")
        ),
        SyncStateKind::Ahead => format!(
            "Ahead by {} commit{} ({}).",
            sync.ahead,
            if sync.ahead == 1 { "" } else { "s" },
            sync.remote_name.as_deref().unwrap_or("origin")
        ),
        SyncStateKind::Behind => format!(
            "Behind by {} commit{} ({}). Pull to fast-forward.",
            sync.behind,
            if sync.behind == 1 { "" } else { "s" },
            sync.remote_name.as_deref().unwrap_or("origin")
        ),
        SyncStateKind::Diverged => format!(
            "Diverged: ahead {} / behind {} ({}). Pull creates a merge commit.",
            sync.ahead,
            sync.behind,
            sync.remote_name.as_deref().unwrap_or("origin")
        ),
    }
}

fn sync_commit_row(commit: &SyncCommit, lane_color: gpui::Rgba) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .w_full()
        .px_1()
        .py(px(2.))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .w(px(14.))
                .child(div().w(px(9.)).h(px(9.)).rounded_full().bg(lane_color))
                .child(div().w(px(2.)).h(px(10.)).bg(theme::border_color())),
        )
        .child(
            div()
                .px_1()
                .rounded(px(theme::RADIUS_BADGE))
                .bg(theme::accent_badge_tint())
                .text_color(theme::accent_badge_text())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child(commit.short_id.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_primary())
                .child(commit.subject.clone()),
        )
        .into_any_element()
}

fn lane_block(
    title: String,
    commits: &[SyncCommit],
    lane_color: gpui::Rgba,
    total: usize,
) -> AnyElement {
    let mut block = div().flex().flex_col().gap(px(2.)).child(
        div()
            .text_size(px(theme::TEXT_SIZE_BUTTON))
            .text_color(theme::text_muted())
            .child(title),
    );
    if commits.is_empty() {
        block = block.child(
            div()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_muted())
                .child("(none)"),
        );
    } else {
        for commit in commits {
            block = block.child(sync_commit_row(commit, lane_color));
        }
        if total > commits.len() {
            block = block.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(format!("… and {} more", total - commits.len())),
            );
        }
    }
    block.into_any_element()
}

fn render_sync_graph(
    sync: Option<&crate::git::remote::SyncGraph>,
    _selected: Option<&str>,
) -> AnyElement {
    let Some(sync) = sync else {
        return div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_label("Sync"))
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("Loading remote state…"),
            )
            .into_any_element();
    };
    let local_label = sync
        .local_branch
        .clone()
        .unwrap_or_else(|| "(detached)".to_string());
    let remote_label = match (&sync.remote_name, &sync.local_branch) {
        (Some(remote), Some(branch)) => format!("{remote}/{branch}"),
        (Some(remote), None) => remote.clone(),
        _ => "(no remote branch)".to_string(),
    };
    let mut graph = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_label("Sync"))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(sync_detail_row("Local", &local_label))
                .child(sync_detail_row("Remote", &remote_label))
                .child(
                    div()
                        .w_full()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_primary())
                        .child(sync_status_text(sync)),
                ),
        );
    if sync.state != SyncStateKind::NoRemotes
        && sync.state != SyncStateKind::NoRemoteBranch
        && sync.state != SyncStateKind::Detached
        && sync.state != SyncStateKind::Unborn
    {
        graph = graph.child(lane_block(
            format!("Local only (ahead {})", sync.ahead),
            &sync.local_only,
            theme::accent(),
            sync.ahead,
        ));
        if let Some(base) = &sync.merge_base {
            graph = graph.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_BUTTON))
                    .bg(theme::hunk_background())
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .text_color(theme::text_muted())
                            .child("Merge base"),
                    )
                    .child(
                        div()
                            .px_1()
                            .rounded(px(theme::RADIUS_BADGE))
                            .bg(theme::accent_badge_tint())
                            .text_color(theme::accent_badge_text())
                            .text_size(px(theme::TEXT_SIZE_BADGE))
                            .child(base.short_id.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .text_color(theme::text_muted())
                            .child(base.subject.clone()),
                    ),
            );
        }
        graph = graph.child(lane_block(
            format!("Remote only (behind {})", sync.behind),
            &sync.remote_only,
            theme::status_color(crate::git::FileChangeKind::Added),
            sync.behind,
        ));
    }
    graph.into_any_element()
}

fn form_shell(title: &str, children: Vec<AnyElement>) -> AnyElement {
    let mut shell = div()
        .flex()
        .flex_col()
        .gap_2()
        .w_full()
        .p_2()
        .rounded(px(theme::RADIUS_MENU))
        .bg(theme::surface_raised())
        .border_1()
        .border_color(theme::border_color())
        .child(
            div()
                .text_size(px(theme::TEXT_SIZE_BODY))
                .text_color(theme::text_primary())
                .child(title.to_string()),
        );
    for child in children {
        shell = shell.child(child);
    }
    shell.into_any_element()
}

fn form_field(label: &str, input: Entity<TextFieldView>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(label))
        .child(input)
        .into_any_element()
}

fn form_buttons(
    entity: &Entity<AppView>,
    save_id: &'static str,
    save_label: &str,
    disabled: bool,
    on_save: impl Fn(&mut AppView, &mut Context<AppView>) + 'static,
) -> AnyElement {
    let cancel_entity = entity.clone();
    let save_entity = entity.clone();
    div()
        .flex()
        .flex_row()
        .gap_1()
        .child(menu_button(
            save_id,
            save_label.to_string(),
            disabled,
            false,
            entity_handler(save_entity, move |view, _ev, _w, cx| on_save(view, cx)),
        ))
        .child(menu_button(
            "origin-form-cancel",
            "Cancel".to_string(),
            false,
            false,
            entity_handler(cancel_entity, move |view, _ev, _w, cx| {
                view.close_origin_form(cx);
            }),
        ))
        .into_any_element()
}

fn render_origin_forms(
    view: &AppView,
    _cx: &mut Context<AppView>,
    entity: &Entity<AppView>,
) -> AnyElement {
    let busy = view.state.busy || view.state.origin.op_running.is_some();
    match view.state.origin.form {
        OriginForm::None | OriginForm::Credentials => div().into_any_element(),
        OriginForm::AddRemote => form_shell(
            "Add remote",
            vec![
                form_field("Name", view.origin_inputs.remote_name.clone()),
                form_field("Fetch URL", view.origin_inputs.remote_url.clone()),
                form_field(
                    "Push URL (optional)",
                    view.origin_inputs.remote_push_url.clone(),
                ),
                form_buttons(entity, "origin-add-save", "Add remote", busy, |view, cx| {
                    view.submit_add_remote(cx);
                }),
            ],
        ),
        OriginForm::EditRemote => {
            let name = view
                .state
                .origin
                .selected_remote
                .clone()
                .unwrap_or_default();
            form_shell(
                &format!("Edit remote \"{name}\""),
                vec![
                    form_field("Fetch URL", view.origin_inputs.remote_url.clone()),
                    form_field(
                        "Push URL (optional, blank clears)",
                        view.origin_inputs.remote_push_url.clone(),
                    ),
                    form_buttons(
                        entity,
                        "origin-edit-save",
                        "Save changes",
                        busy,
                        |view, cx| {
                            view.submit_edit_remote(cx);
                        },
                    ),
                ],
            )
        }
        OriginForm::RenameRemote => form_shell(
            "Rename remote",
            vec![
                form_field("New name", view.origin_inputs.rename_name.clone()),
                form_buttons(entity, "origin-rename-save", "Rename", busy, |view, cx| {
                    view.submit_rename_remote(cx);
                }),
            ],
        ),
    }
}

/// Header toggle for the Origin panel, shown immediately left of the
/// Repositories toggle. Accent-filled while the panel is open.
pub(crate) fn origin_toggle_button(open: bool) -> Stateful<gpui::Div> {
    let foreground = if open {
        theme::text_on_light_accent()
    } else {
        theme::text_primary()
    };
    div()
        .id("toggle-origin-sidebar")
        .flex()
        .items_center()
        .justify_center()
        .w(px(theme::BUTTON_HEIGHT_PRIMARY))
        .h(px(theme::BUTTON_HEIGHT_PRIMARY))
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(if open {
            theme::accent()
        } else {
            theme::soft_button_color(false, false, false)
        })
        .border_1()
        .border_color(if open {
            theme::accent()
        } else {
            theme::border_color()
        })
        .text_color(foreground)
        .child(
            svg()
                .path("icons/origin.svg")
                .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                .text_color(foreground),
        )
}
