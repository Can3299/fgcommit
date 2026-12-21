//! Remote right-hand panel: remote selector, sync graph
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

use super::{
    AppView, entity_handler, finish_button, menu_button, overlay_backdrop, with_button_tooltip,
};
use crate::app::repository_store::RemoteOrderPreference;
use crate::app::state::{RemoteForm, RemoteOpKind, RemoteState, identity_initials, move_remote};
use crate::git::remote::{
    ForcePushPlan, IdentityProfile, RemoteCredentialPreference, SessionCredential, SyncCommit,
    SyncStateKind,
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

/// Text editors owned by the Remote panel. Entities persist across
/// re-renders so caret/focus survive; values are read at submit time.
/// The password field is masked and its text is never synced into
/// long-lived model state beyond the session-only slot.
pub struct RemoteInputs {
    pub remote_name: Entity<TextFieldView>,
    pub remote_url: Entity<TextFieldView>,
    pub remote_push_url: Entity<TextFieldView>,
    pub rename_name: Entity<TextFieldView>,
    pub cred_username: Entity<TextFieldView>,
    pub cred_password: Entity<TextFieldView>,
    pub cred_ssh_key: Entity<TextFieldView>,
    /// Git identity editor fields used by the Manage Account popup.
    pub profile_name: Entity<TextFieldView>,
    pub profile_email: Entity<TextFieldView>,
}

impl RemoteInputs {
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
            profile_name: cx.new(|cx| TextFieldView::new(cx, "Full name")),
            profile_email: cx.new(|cx| TextFieldView::new(cx, "Email address")),
        }
    }

    fn set(&self, entity: &Entity<TextFieldView>, text: &str, cx: &mut Context<AppView>) {
        entity.update(cx, |input, cx| input.set_text(text, cx));
    }

    pub fn clear_password(&self, cx: &mut Context<AppView>) {
        self.set(&self.cred_password, "", cx);
    }

    /// Clear every Remote editor (repository switch). Session secrets
    /// in the model are cleared by the caller alongside this.
    pub fn clear_all(&self, cx: &mut Context<AppView>) {
        self.set(&self.remote_name, "", cx);
        self.set(&self.remote_url, "", cx);
        self.set(&self.remote_push_url, "", cx);
        self.set(&self.rename_name, "", cx);
        self.set(&self.cred_username, "", cx);
        self.clear_password(cx);
        self.set(&self.cred_ssh_key, "", cx);
        self.set(&self.profile_name, "", cx);
        self.set(&self.profile_email, "", cx);
    }

    pub fn text_of(&self, entity: &Entity<TextFieldView>, cx: &App) -> String {
        entity.read(cx).state().text().to_string()
    }
}

fn remote_error_string(err: anyhow::Error, secrets: &[String]) -> String {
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

    fn remote_preference(&self) -> Option<RemoteCredentialPreference> {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        let remote = self.state.remote.selected_remote.as_ref()?;
        self.remote_credentials
            .iter()
            .find(|pref| pref.repo == repo && pref.remote == *remote)
            .cloned()
    }

    fn upsert_remote_preference(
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

    fn remove_remote_preference(&mut self, remote: &str, cx: &mut Context<Self>) {
        let repo = self.state.repo_path.to_string_lossy().into_owned();
        self.remote_credentials
            .retain(|p| !(p.repo == repo && p.remote == remote));
        self.persist_repositories(cx, true);
    }

    /// Session credentials collected from the panel fields right now.
    /// The password is read from the masked entity at action time and
    /// held only in session state (never persisted, never logged).
    fn remote_session_credential(&mut self, cx: &mut Context<Self>) -> Option<SessionCredential> {
        let inputs = &self.remote_inputs;
        let username = inputs.text_of(&inputs.cred_username, cx).trim().to_string();
        let password = inputs.text_of(&inputs.cred_password, cx);
        let ssh_key = inputs.text_of(&inputs.cred_ssh_key, cx).trim().to_string();
        let pref = self.remote_preference();
        if !password.is_empty() {
            self.state.remote.session_password = Some(password.clone());
        }
        if !username.is_empty() {
            self.state.remote.session_username = Some(username.clone());
        }
        let credential = SessionCredential {
            username: (!username.is_empty())
                .then_some(username)
                .or_else(|| self.state.remote.session_username.clone())
                .or_else(|| pref.as_ref().and_then(|p| p.username.clone())),
            password: (!password.is_empty())
                .then_some(password)
                .or_else(|| self.state.remote.session_password.clone()),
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

    fn remote_session_password_present(&self, cx: &App) -> bool {
        !self
            .remote_inputs
            .text_of(&self.remote_inputs.cred_password, cx)
            .is_empty()
            || self
                .state
                .remote
                .session_password
                .as_ref()
                .is_some_and(|p| !p.is_empty())
    }

    /// URL a remote operation would authenticate against.
    fn remote_op_url(&self, push: bool) -> Option<String> {
        let info = self.state.remote.selected_info()?;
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
    fn remote_needs_prompt(&self, cx: &App, push: bool) -> bool {
        let Some(url) = self.remote_op_url(push) else {
            return false;
        };
        if self.remote_session_password_present(cx) {
            return false;
        }
        crate::git::remote::is_https_url(&url) && !self.state.remote.has_credential_helper
    }

    fn clear_remote_password(&mut self, cx: &mut Context<Self>) {
        self.remote_inputs.clear_password(cx);
        self.state.remote.clear_session_credentials();
    }

    // -- Selection ------------------------------------------------------------

    /// Select a remote and load its saved credential preferences into
    /// the fields (password is never saved, so it stays cleared).
    pub(crate) fn select_remote(&mut self, name: String, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() {
            return;
        }
        self.state.remote.selected_remote = Some(name);
        self.state.remote.remote_dropdown_open = false;
        self.state.remote.form = RemoteForm::None;
        self.state.remote.pending_op = None;
        self.state.remote.auth_reprompted = false;
        self.state.remote.error = None;
        self.clear_remote_password(cx);
        self.state.remote.session_username = None;
        let pref = self.remote_preference();
        let username = pref
            .as_ref()
            .and_then(|p| p.username.clone())
            .unwrap_or_default();
        let ssh_key = pref
            .as_ref()
            .and_then(|p| p.ssh_key_path.clone())
            .unwrap_or_default();
        self.remote_inputs
            .set(&self.remote_inputs.cred_username, &username, cx);
        self.remote_inputs
            .set(&self.remote_inputs.cred_ssh_key, &ssh_key, cx);
        self.state.remote.credential_ssh_key = ssh_key;
        cx.notify();
        self.refresh_status(cx, false);
    }

    // -- Fetch / Pull / Push -----------------------------------------------------

    fn request_remote_op(&mut self, kind: RemoteOpKind, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.remote.selected_info().is_none() {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        }
        // A fresh user action may use its one auth re-prompt.
        self.state.remote.auth_reprompted = false;
        let push = matches!(kind, RemoteOpKind::Push | RemoteOpKind::ForcePush);
        if self.remote_needs_prompt(cx, push) {
            self.state.remote.pending_op = Some(kind);
            self.state.remote.form = RemoteForm::Credentials;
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
        self.execute_remote_op(kind, None, cx);
    }

    fn execute_remote_op(
        &mut self,
        kind: RemoteOpKind,
        force_plan: Option<ForcePushPlan>,
        cx: &mut Context<Self>,
    ) {
        if self.state.remote.op_running.is_some() {
            return;
        }
        let Some(remote_name) = self.state.remote.selected_remote.clone() else {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        };
        let repo_path = self.state.repo_path.clone();
        let session = self.remote_session_credential(cx);
        let pref = self.remote_preference();
        let secrets: Vec<String> = session
            .as_ref()
            .and_then(|s| s.password.clone())
            .filter(|p| !p.is_empty())
            .into_iter()
            .collect();
        let generation = self.repo_gen;
        self.state.remote.op_running = Some(kind);
        self.state.remote.error = None;
        self.state.clear_toast();
        self.begin_busy(cx);
        let expected_tip = force_plan.as_ref().map(|plan| plan.remote_tip.clone());
        match kind {
            RemoteOpKind::Fetch => {
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::fetch_remote(&repo_path, &remote_name, session, pref)
                            .map(|()| format!("Fetched from {remote_name}."))
                            .map_err(|e| remote_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_remote_op_finished(kind, generation, result, cx);
                    },
                );
            }
            RemoteOpKind::Pull => {
                let secrets_bg = secrets.clone();
                self.spawn_bg(
                    cx,
                    move || {
                        crate::git::remote::pull_remote(&repo_path, &remote_name, session, pref)
                            .map(|o| o.message)
                            .map_err(|e| remote_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_remote_op_finished(kind, generation, result, cx);
                    },
                );
            }
            RemoteOpKind::Push => {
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
                        .map_err(|e| remote_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_remote_op_finished(kind, generation, result, cx);
                    },
                );
            }
            RemoteOpKind::ForcePush => {
                let Some(_plan) = force_plan else {
                    self.state.remote.op_running = None;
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
                        .map_err(|e| remote_error_string(e, &secrets_bg))
                    },
                    move |view, result, cx| {
                        view.apply_remote_op_finished(kind, generation, result, cx);
                    },
                );
            }
        }
    }

    fn apply_remote_op_finished(
        &mut self,
        kind: RemoteOpKind,
        generation: u64,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.repo_gen {
            log::debug!("dropping stale remote operation result");
            return;
        }
        self.state.remote.op_running = None;
        self.state.clear_busy();
        match result {
            Ok(message) => {
                self.state.remote.pending_op = None;
                self.state.remote.auth_reprompted = false;
                self.state.remote.error = None;
                if self.state.remote.form == RemoteForm::Credentials {
                    self.state.remote.form = RemoteForm::None;
                }
                self.show_success(message, cx);
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.handle_remote_failure(kind, message, cx),
        }
        cx.notify();
    }

    /// Authentication failures get exactly one interactive re-prompt:
    /// the session secret is cleared, the credential form opens with
    /// the operation still pending, and a second failure is a plain
    /// error. Successful operations reset the budget.
    fn handle_remote_failure(
        &mut self,
        kind: RemoteOpKind,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let (auth, clean) = is_auth_error(&message);
        if auth && !self.state.remote.auth_reprompted {
            self.state.remote.auth_reprompted = true;
            self.state.remote.pending_op = Some(kind);
            self.state.remote.form = RemoteForm::Credentials;
            self.state.remote.error = None;
            self.clear_remote_password(cx);
            self.show_info(
                "Authentication failed. Enter credentials below and continue; \
                 they are kept for this session only."
                    .to_string(),
                cx,
            );
            cx.notify();
            return;
        }
        self.state.remote.pending_op = None;
        self.state.remote.auth_reprompted = false;
        self.state.remote.error = Some(clean.clone());
        self.show_error(clean, cx);
    }

    /// Credential prompt "Continue": collect the session secret on the
    /// foreground thread first, then start the pending operation.
    pub(crate) fn resume_pending_remote_op(
        &mut self,
        window_handle: Option<WindowHandle<AppView>>,
        cx: &mut Context<Self>,
    ) {
        let Some(kind) = self.state.remote.pending_op.take() else {
            return;
        };
        self.state.remote.form = RemoteForm::None;
        // Materialize the session credential now (before any bg task).
        let _ = self.remote_session_credential(cx);
        match kind {
            RemoteOpKind::ForcePush => {
                self.request_force_push(window_handle, cx, false);
            }
            other => self.execute_remote_op(other, None, cx),
        }
    }

    pub(crate) fn cancel_pending_remote_op(&mut self, cx: &mut Context<Self>) {
        self.state.remote.pending_op = None;
        self.state.remote.auth_reprompted = false;
        self.state.remote.form = RemoteForm::None;
        self.clear_remote_password(cx);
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
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.remote.selected_info().is_none() {
            self.show_error("Select or add a remote first.".to_string(), cx);
            return;
        }
        if fresh_action {
            self.state.remote.auth_reprompted = false;
        }
        if self.remote_needs_prompt(cx, true) {
            self.state.remote.pending_op = Some(RemoteOpKind::ForcePush);
            self.state.remote.form = RemoteForm::Credentials;
            self.show_info(
                "Force Push needs credentials. Enter them below; they are kept for this session only."
                    .to_string(),
                cx,
            );
            cx.notify();
            return;
        }
        let Some(remote_name) = self.state.remote.selected_remote.clone() else {
            return;
        };
        let repo_path = self.state.repo_path.clone();
        let session = self.remote_session_credential(cx);
        let pref = self.remote_preference();
        let secrets: Vec<String> = session
            .as_ref()
            .and_then(|s| s.password.clone())
            .filter(|p| !p.is_empty())
            .into_iter()
            .collect();
        let generation = self.repo_gen;
        self.state.remote.op_running = Some(RemoteOpKind::ForcePush);
        self.state.clear_toast();
        self.begin_busy(cx);
        let background = cx.background_spawn(async move {
            crate::git::remote::prepare_force_push(&repo_path, &remote_name, session, pref)
                .map_err(|e| remote_error_string(e, &secrets))
        });
        // Apply the result through the window handle (when available) so the
        // modal prompt receives both the view and the window in one update;
        // nesting this inside `view.update` would lease the root entity twice.
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match window_handle {
                Some(handle) => {
                    let applied = handle.update(cx, move |view, window, cx| {
                        view.apply_force_push_prepared(generation, result, Some(window), cx);
                    });
                    if applied.is_err() {
                        log::warn!("force-push prompt window is gone");
                    }
                }
                None => {
                    let applied = view.update(cx, |view, cx| {
                        view.apply_force_push_prepared(generation, result, None, cx);
                    });
                    if applied.is_err() {
                        log::warn!("view gone while applying force-push preparation");
                    }
                }
            }
        })
        .detach();
    }

    fn apply_force_push_prepared(
        &mut self,
        generation: u64,
        result: Result<ForcePushPlan, String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.repo_gen {
            log::debug!("dropping stale force-push preparation");
            return;
        }
        self.state.remote.op_running = None;
        self.state.clear_busy();
        match result {
            Ok(plan) => match window {
                Some(window) => self.show_force_push_prompt(plan, window, cx),
                None => {
                    log::warn!("force-push confirmation has no window to prompt from");
                }
            },
            Err(message) => {
                self.handle_remote_failure(RemoteOpKind::ForcePush, message, cx);
            }
        }
        cx.notify();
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
                    view.execute_remote_op(RemoteOpKind::ForcePush, Some(plan), cx);
                }
            },
        );
    }

    // -- Remote add / edit / rename / remove ------------------------------------

    pub(crate) fn open_add_remote_form(&mut self, cx: &mut Context<Self>) {
        self.state.remote.form = RemoteForm::AddRemote;
        self.state.remote.error = None;
        self.remote_inputs
            .set(&self.remote_inputs.remote_name, "", cx);
        self.remote_inputs
            .set(&self.remote_inputs.remote_url, "", cx);
        self.remote_inputs
            .set(&self.remote_inputs.remote_push_url, "", cx);
        self.pending_focus = Some(self.remote_inputs.remote_name.clone());
        cx.notify();
    }

    pub(crate) fn open_edit_remote_form(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.state.remote.selected_info().cloned() else {
            return;
        };
        self.state.remote.form = RemoteForm::EditRemote;
        self.state.remote.error = None;
        self.remote_inputs.set(
            &self.remote_inputs.remote_url,
            info.url.as_deref().unwrap_or(""),
            cx,
        );
        self.remote_inputs.set(
            &self.remote_inputs.remote_push_url,
            info.push_url.as_deref().unwrap_or(""),
            cx,
        );
        self.pending_focus = Some(self.remote_inputs.remote_url.clone());
        cx.notify();
    }

    pub(crate) fn open_rename_remote_form(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.state.remote.selected_remote.clone() else {
            return;
        };
        self.state.remote.form = RemoteForm::RenameRemote;
        self.state.remote.error = None;
        self.remote_inputs
            .set(&self.remote_inputs.rename_name, &name, cx);
        self.pending_focus = Some(self.remote_inputs.rename_name.clone());
        cx.notify();
    }

    pub(crate) fn close_remote_form(&mut self, cx: &mut Context<Self>) {
        self.state.remote.form = RemoteForm::None;
        cx.notify();
    }

    pub(crate) fn submit_add_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let name = self
            .remote_inputs
            .text_of(&self.remote_inputs.remote_name, cx)
            .trim()
            .to_string();
        let url = self
            .remote_inputs
            .text_of(&self.remote_inputs.remote_url, cx)
            .trim()
            .to_string();
        let push_url = self
            .remote_inputs
            .text_of(&self.remote_inputs.remote_push_url, cx)
            .trim()
            .to_string();
        if name.is_empty() || url.is_empty() {
            self.show_error("Remote name and fetch URL are required.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        self.state.remote.op_running = Some(RemoteOpKind::Fetch);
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
                view.state.remote.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(new_name) => {
                        view.state.remote.form = RemoteForm::None;
                        view.state.remote.selected_remote = Some(new_name.clone());
                        view.append_remote_order(&new_name, cx);
                        view.show_success(format!("Added remote \"{new_name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.remote.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn submit_edit_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(old_name) = self.state.remote.selected_remote.clone() else {
            return;
        };
        let url = self
            .remote_inputs
            .text_of(&self.remote_inputs.remote_url, cx)
            .trim()
            .to_string();
        let push_url = self
            .remote_inputs
            .text_of(&self.remote_inputs.remote_push_url, cx)
            .trim()
            .to_string();
        if url.is_empty() {
            self.show_error("Fetch URL is required.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        self.state.remote.op_running = Some(RemoteOpKind::Fetch);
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
                view.state.remote.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(name) => {
                        view.state.remote.form = RemoteForm::None;
                        view.show_success(format!("Updated remote \"{name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.remote.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn submit_rename_remote(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(old_name) = self.state.remote.selected_remote.clone() else {
            return;
        };
        let new_name = self
            .remote_inputs
            .text_of(&self.remote_inputs.rename_name, cx)
            .trim()
            .to_string();
        if new_name.is_empty() || new_name == old_name {
            self.show_error("Enter a new remote name.".to_string(), cx);
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let old_for_apply = old_name.clone();
        self.state.remote.op_running = Some(RemoteOpKind::Fetch);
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
                view.state.remote.op_running = None;
                view.state.clear_busy();
                match result {
                    Ok(name) => {
                        view.state.remote.form = RemoteForm::None;
                        if view.state.remote.selected_remote.as_deref()
                            == Some(old_for_apply.as_str())
                        {
                            view.state.remote.selected_remote = Some(name.clone());
                        }
                        view.rename_remote_preference(&old_for_apply, &name, cx);
                        view.rename_remote_order(&old_for_apply, &name, cx);
                        view.show_success(format!("Renamed remote to \"{name}\"."), cx);
                        view.refresh_status(cx, false);
                        view.load_history(cx, false);
                    }
                    Err(message) => {
                        view.state.remote.error = Some(message.clone());
                        view.show_error(message, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    fn rename_remote_preference(&mut self, old_name: &str, new_name: &str, cx: &mut Context<Self>) {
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
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let Some(name) = self.state.remote.selected_remote.clone() else {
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
                view.state.remote.op_running = Some(RemoteOpKind::Fetch);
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
                        view.state.remote.op_running = None;
                        view.state.clear_busy();
                        match result {
                            Ok(()) => {
                                view.state.remote.form = RemoteForm::None;
                                if view.state.remote.selected_remote.as_deref()
                                    == Some(removed.as_str())
                                {
                                    view.state.remote.selected_remote = None;
                                }
                                view.remove_remote_preference(&removed, cx);
                                view.remove_remote_order(&removed, cx);
                                view.show_success(format!("Removed remote \"{removed}\"."), cx);
                                view.refresh_status(cx, false);
                                view.load_history(cx, false);
                            }
                            Err(message) => {
                                view.state.remote.error = Some(message.clone());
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
        let Some(remote) = self.state.remote.selected_remote.clone() else {
            self.show_error("Select a remote first.".to_string(), cx);
            return;
        };
        let username = self
            .remote_inputs
            .text_of(&self.remote_inputs.cred_username, cx)
            .trim()
            .to_string();
        let ssh_key = self
            .remote_inputs
            .text_of(&self.remote_inputs.cred_ssh_key, cx)
            .trim()
            .to_string();
        let url = self.remote_op_url(false).unwrap_or_default();
        let auth_kind = if !ssh_key.is_empty() {
            "ssh-key"
        } else if crate::git::remote::is_ssh_url(&url) {
            "ssh-agent"
        } else if self.state.remote.has_credential_helper {
            "credential-helper"
        } else if !username.is_empty() || self.remote_session_password_present(cx) {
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
        self.upsert_remote_preference(pref, cx);
        self.show_success(
            "Credential settings saved. Passwords are never saved.".to_string(),
            cx,
        );
    }

    pub(crate) fn clear_credential_settings(&mut self, cx: &mut Context<Self>) {
        let Some(remote) = self.state.remote.selected_remote.clone() else {
            return;
        };
        self.remove_remote_preference(&remote, cx);
        self.remote_inputs
            .set(&self.remote_inputs.cred_username, "", cx);
        self.remote_inputs
            .set(&self.remote_inputs.cred_ssh_key, "", cx);
        self.state.remote.credential_ssh_key.clear();
        self.clear_remote_password(cx);
        self.state.remote.session_username = None;
        self.show_success("Saved credential settings cleared.".to_string(), cx);
        cx.notify();
    }

    /// Clear all Remote editor text and session credentials (called on
    /// repository switch alongside the model reset).
    pub(crate) fn reset_remote_inputs(&mut self, cx: &mut Context<Self>) {
        self.remote_inputs.clear_all(cx);
    }

    // -- Popover / settings lifecycle -----------------------------------------

    pub(crate) fn toggle_remote_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.state.remote.toggle_remote_dropdown();
        cx.notify();
    }

    pub(crate) fn toggle_profile_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.state.remote.toggle_profile_dropdown();
        cx.notify();
    }

    pub(crate) fn open_remote_settings(&mut self, cx: &mut Context<Self>) {
        self.state.remote.open_remote_settings();
        cx.notify();
    }

    pub(crate) fn close_remote_settings(&mut self, cx: &mut Context<Self>) {
        self.state.remote.remote_settings_open = false;
        self.state.remote.form = RemoteForm::None;
        cx.notify();
    }

    pub(crate) fn close_profile_settings(&mut self, cx: &mut Context<Self>) {
        self.state.remote.profile_settings_open = false;
        self.state.remote.profile_account_dropdown_open = false;
        cx.notify();
    }

    pub(crate) fn toggle_profile_account_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.state.remote.toggle_profile_account_dropdown();
        cx.notify();
    }

    /// Revert the Manage Account editor fields to the loaded baseline
    /// (blank for a new account), returning the footer to Done-only.
    pub(crate) fn discard_profile_changes(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let (name, email) = self.state.remote.discard_profile_draft();
        self.remote_inputs
            .set(&self.remote_inputs.profile_name, &name, cx);
        self.remote_inputs
            .set(&self.remote_inputs.profile_email, &email, cx);
        cx.notify();
    }

    // -- Remote display order ---------------------------------------------------

    fn current_repo_key(&self) -> String {
        self.state.repo_path.to_string_lossy().into_owned()
    }

    /// Persist the current in-memory remote order for this repository.
    fn persist_current_remote_order(&mut self, cx: &mut Context<Self>) {
        let repo = self.current_repo_key();
        let names: Vec<String> = self
            .state
            .remote
            .remotes
            .iter()
            .map(|remote| remote.name.clone())
            .collect();
        self.remote_orders.retain(|order| order.repo != repo);
        self.remote_orders
            .push(RemoteOrderPreference { repo, names });
        self.persist_repositories(cx, true);
    }

    /// Append a newly added remote to the saved order (when one exists
    /// for this repository; otherwise snapshots keep alphabetical order).
    fn append_remote_order(&mut self, name: &str, cx: &mut Context<Self>) {
        let repo = self.current_repo_key();
        let Some(order) = self.remote_orders.iter_mut().find(|o| o.repo == repo) else {
            return;
        };
        if !order.names.iter().any(|existing| existing == name) {
            order.names.push(name.to_string());
        }
        self.persist_repositories(cx, true);
    }

    fn rename_remote_order(&mut self, old_name: &str, new_name: &str, cx: &mut Context<Self>) {
        let repo = self.current_repo_key();
        let Some(order) = self.remote_orders.iter_mut().find(|o| o.repo == repo) else {
            return;
        };
        for existing in &mut order.names {
            if existing == old_name {
                *existing = new_name.to_string();
            }
        }
        self.persist_repositories(cx, true);
    }

    fn remove_remote_order(&mut self, name: &str, cx: &mut Context<Self>) {
        let repo = self.current_repo_key();
        let Some(order) = self.remote_orders.iter_mut().find(|o| o.repo == repo) else {
            return;
        };
        order.names.retain(|existing| existing != name);
        self.persist_repositories(cx, true);
    }

    /// Move the remote at `index` one step up or down in the Settings
    /// list and persist the new display order for this repository.
    pub(crate) fn move_remote_by(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let len = self.state.remote.remotes.len();
        let target = if up {
            index.checked_sub(1)
        } else {
            (index + 1 < len).then_some(index + 1)
        };
        let Some(target) = target else {
            return;
        };
        if move_remote(&mut self.state.remote.remotes, index, target) {
            self.persist_current_remote_order(cx);
            cx.notify();
        }
    }

    /// Select `name` and open its URL edit form (Settings popup rows).
    pub(crate) fn open_edit_remote_named(&mut self, name: String, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.select_remote(name, cx);
        self.open_edit_remote_form(cx);
    }

    /// Select `name` and open its rename form (Settings popup rows).
    pub(crate) fn open_rename_remote_named(&mut self, name: String, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.select_remote(name, cx);
        self.open_rename_remote_form(cx);
    }

    // -- Identity profiles -------------------------------------------------------

    fn matching_identity_profile(&self) -> Option<IdentityProfile> {
        RemoteState::matching_profile(&self.state.remote.identity, &self.identity_profiles).cloned()
    }

    /// Insert `profile`, replacing `original` in place when editing one.
    fn upsert_identity_profile(
        &mut self,
        profile: &IdentityProfile,
        original: Option<&IdentityProfile>,
    ) {
        if let Some(old) = original
            && let Some(position) = self
                .identity_profiles
                .iter()
                .position(|existing| existing == old)
        {
            self.identity_profiles[position] = profile.clone();
            return;
        }
        if !self.identity_profiles.contains(profile) {
            self.identity_profiles.push(profile.clone());
        }
    }

    /// Load the current repository identity into the profile editor
    /// fields and set the draft to editing it. A completely
    /// unconfigured identity loads no baseline (no account selected,
    /// detail section hidden) until the user picks or adds one.
    fn load_current_identity_into_editor(&mut self, cx: &mut Context<Self>) {
        let identity = &self.state.remote.identity;
        let name = identity.name.clone().unwrap_or_default();
        let email = identity.email.clone().unwrap_or_default();
        let baseline = if name.trim().is_empty() && email.trim().is_empty() {
            None
        } else {
            Some(IdentityProfile {
                name: name.clone(),
                email: email.clone(),
            })
        };
        let has_baseline = baseline.is_some();
        let original = self.matching_identity_profile();
        self.state
            .remote
            .begin_profile_draft(baseline, original, false);
        self.remote_inputs
            .set(&self.remote_inputs.profile_name, &name, cx);
        self.remote_inputs
            .set(&self.remote_inputs.profile_email, &email, cx);
        if has_baseline {
            self.pending_focus = Some(self.remote_inputs.profile_name.clone());
        }
    }

    /// Open the Manage Account popup editing the current identity.
    pub(crate) fn open_profile_settings_current(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.state.remote.close_popups();
        self.state.remote.profile_settings_open = true;
        self.load_current_identity_into_editor(cx);
        cx.notify();
    }

    /// Open the Manage Account popup with a blank new-account draft.
    pub(crate) fn open_profile_settings_add(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        self.state.remote.close_popups();
        self.state.remote.profile_settings_open = true;
        self.state.remote.begin_profile_draft(
            Some(IdentityProfile {
                name: String::new(),
                email: String::new(),
            }),
            None,
            true,
        );
        self.remote_inputs
            .set(&self.remote_inputs.profile_name, "", cx);
        self.remote_inputs
            .set(&self.remote_inputs.profile_email, "", cx);
        self.pending_focus = Some(self.remote_inputs.profile_name.clone());
        cx.notify();
    }

    /// Load a saved preset into the profile editor fields for editing
    /// (Manage Account dropdown selection). While the current draft
    /// has unsaved edits the rows are disabled in the UI; this guard
    /// keeps the invariant if the handler is reached anyway.
    pub(crate) fn edit_identity_profile(
        &mut self,
        profile: IdentityProfile,
        cx: &mut Context<Self>,
    ) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.remote.profile_draft_dirty() {
            return;
        }
        self.state
            .remote
            .begin_profile_draft(Some(profile.clone()), Some(profile.clone()), false);
        self.remote_inputs
            .set(&self.remote_inputs.profile_name, &profile.name, cx);
        self.remote_inputs
            .set(&self.remote_inputs.profile_email, &profile.email, cx);
        self.pending_focus = Some(self.remote_inputs.profile_name.clone());
        cx.notify();
    }

    /// Switch the current repository identity to `profile`. When
    /// `preset_original` is `Some`, the preset is also upserted
    /// (replacing the inner original, or inserted when it is `None`)
    /// after the identity write succeeds.
    fn apply_identity(
        &mut self,
        profile: IdentityProfile,
        preset_original: Option<Option<IdentityProfile>>,
        cx: &mut Context<Self>,
    ) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let write_name = profile.name.clone();
        let write_email = profile.email.clone();
        self.begin_busy(cx);
        self.spawn_bg(
            cx,
            move || {
                crate::git::remote::set_identity(&repo_path, &write_name, &write_email)
                    .map_err(|e| format!("{e:#}"))
            },
            move |view, result, cx| {
                if generation != view.repo_gen {
                    log::debug!("dropping stale identity switch result");
                    return;
                }
                view.state.clear_busy();
                match result {
                    Ok(identity) => {
                        view.state.remote.identity = identity;
                        if let Some(original) = &preset_original {
                            view.upsert_identity_profile(&profile, original.as_ref());
                            view.persist_repositories(cx, true);
                        }
                        view.state.remote.profile_dropdown_open = false;
                        view.state.remote.profile_settings_open = false;
                        view.state.remote.profile_account_dropdown_open = false;
                        view.show_success(
                            format!(
                                "Switched git identity to {} <{}> for this repository.",
                                profile.name, profile.email
                            ),
                            cx,
                        );
                        view.refresh_status(cx, false);
                    }
                    Err(message) => view.show_error(message, cx),
                }
                cx.notify();
            },
        );
    }

    /// Switch to an existing saved preset from the profile dropdown.
    pub(crate) fn switch_identity_profile(
        &mut self,
        profile: IdentityProfile,
        cx: &mut Context<Self>,
    ) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        if self.state.remote.identity.as_profile() == Some(profile.clone()) {
            self.state.remote.profile_dropdown_open = false;
            cx.notify();
            return;
        }
        self.apply_identity(profile, None, cx);
    }

    /// Save the profile editor fields as a preset and apply them to
    /// this repository ("Save and use").
    pub(crate) fn save_identity_from_editor(&mut self, cx: &mut Context<Self>) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let name = self
            .remote_inputs
            .text_of(&self.remote_inputs.profile_name, cx);
        let email = self
            .remote_inputs
            .text_of(&self.remote_inputs.profile_email, cx);
        let (name, email) = match crate::git::remote::validate_identity(&name, &email) {
            Ok(validated) => validated,
            Err(err) => {
                self.show_error(format!("{err:#}"), cx);
                return;
            }
        };
        let profile = IdentityProfile { name, email };
        let original = if self.state.remote.profile_draft_is_new {
            None
        } else {
            self.state.remote.profile_draft_original.clone()
        };
        if self.identity_profiles.contains(&profile) && original.as_ref() != Some(&profile) {
            self.show_error(
                "A saved account with this name and email already exists.".to_string(),
                cx,
            );
            return;
        }
        self.apply_identity(profile, Some(original), cx);
    }

    /// Delete a saved preset after confirmation. The current
    /// repository identity is never changed by deleting a preset.
    pub(crate) fn delete_identity_profile(
        &mut self,
        profile: IdentityProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.remote.op_running.is_some() || self.state.busy {
            return;
        }
        let is_current = self.state.remote.identity.as_profile().as_ref() == Some(&profile);
        let detail = if is_current {
            "This preset matches the identity currently used by this repository. \
             Deleting it only removes the saved preset; the repository identity stays unchanged."
        } else {
            "Only the saved preset is removed. No repository identity is changed."
        };
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Delete saved account {} <{}>?", profile.name, profile.email),
            Some(detail),
            &["Cancel", "Delete account"],
            cx,
            move |view, answer, cx| {
                if answer != 1 {
                    return;
                }
                view.identity_profiles.retain(|p| p != &profile);
                if view.state.remote.profile_draft_original.as_ref() == Some(&profile) {
                    view.load_current_identity_into_editor(cx);
                }
                view.persist_repositories(cx, true);
                view.show_success("Saved account deleted.".to_string(), cx);
                cx.notify();
            },
        );
    }

    // -- Rendering ------------------------------------------------------------

    pub(crate) fn render_remote_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.remote_open() {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let remote = &self.state.remote;
        let op_running = remote.op_running;
        let busy = op_running.is_some() || self.state.busy;
        let selected = remote.selected_info().cloned();
        let sync = remote.sync.clone();
        let detached_or_unborn = matches!(
            sync.as_ref().map(|s| s.state),
            Some(SyncStateKind::Detached) | Some(SyncStateKind::Unborn)
        );
        let has_remote = selected.is_some();
        let actions_disabled = busy || !has_remote;
        let branch_actions_disabled = actions_disabled || detached_or_unborn;

        // Header: remote selector dropdown trigger ----------------------
        let trigger_name = remote
            .selected_remote
            .clone()
            .unwrap_or_else(|| "No remote selected".to_string());
        let trigger_subtitle = match &selected {
            Some(info) => info
                .url
                .as_deref()
                .map(crate::git::remote::parse_remote_host_user)
                .and_then(|(host, _user)| host)
                .unwrap_or_else(|| "Local path".to_string()),
            None => "Add a remote in Settings".to_string(),
        };
        let dropdown_open = remote.remote_dropdown_open;
        let trigger = finish_button(
            div()
                .id("remote-remote-trigger")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .h(px(theme::REMOTE_DROPDOWN_TRIGGER_HEIGHT))
                .px_2()
                .rounded(px(theme::RADIUS_BUTTON))
                .bg(theme::soft_button_color(false, false, busy))
                .border_1()
                .border_color(if dropdown_open {
                    theme::accent()
                } else {
                    theme::border_color()
                })
                .child(
                    svg()
                        .path("icons/remote.svg")
                        .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                        .text_color(theme::accent()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .text_color(theme::text_primary())
                                .child(trigger_name),
                        )
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme::TEXT_SIZE_BUTTON))
                                .text_color(theme::text_muted())
                                .child(trigger_subtitle),
                        ),
                )
                .child(
                    svg()
                        .path("icons/chevron-down.svg")
                        .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                        .text_color(theme::text_muted()),
                ),
            busy,
            theme::soft_button_color(true, false, busy),
            theme::soft_button_color(false, true, busy),
            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.toggle_remote_dropdown(cx);
                cx.stop_propagation();
            }),
        );
        let header = div()
            .p_2()
            .border_b_1()
            .border_color(theme::border_color())
            .child(with_button_tooltip(trigger, "Select remote"));

        // Sync action row -------------------------------------------------
        let running_label = op_running.map(|op| format!("{}…", op.label()));
        let buttons = div()
            .flex()
            .flex_row()
            .gap_1()
            .flex_wrap()
            .child(compact_button(
                "remote-fetch",
                "Fetch".to_string(),
                actions_disabled,
                false,
                entity.clone(),
                |view, _w, cx| view.request_remote_op(RemoteOpKind::Fetch, cx),
            ))
            .child(compact_button(
                "remote-pull",
                "Pull".to_string(),
                branch_actions_disabled,
                false,
                entity.clone(),
                |view, _w, cx| view.request_remote_op(RemoteOpKind::Pull, cx),
            ))
            .child(compact_button(
                "remote-push",
                "Push".to_string(),
                branch_actions_disabled,
                false,
                entity.clone(),
                |view, _w, cx| view.request_remote_op(RemoteOpKind::Push, cx),
            ))
            .child(compact_button(
                "remote-force-push",
                "Force Push".to_string(),
                branch_actions_disabled,
                true,
                entity.clone(),
                |view, window, cx| {
                    let handle = window_handle_of(window);
                    view.request_force_push(handle, cx, true);
                },
            ));
        let error_banner = match &remote.error {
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
        let actions = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(theme::border_color())
            .child(error_banner)
            .child(buttons)
            .child(running_banner);

        // Credential prompt (only while an operation waits for input;
        // the fields move into Settings while that popup is open so
        // each editor entity renders in exactly one place).
        let prompt_banner = if remote.pending_op.is_some() && remote.form == RemoteForm::Credentials
        {
            let kind = remote
                .pending_op
                .map(|op| op.label())
                .unwrap_or("operation");
            let mut banner = div()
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
                );
            if !remote.remote_settings_open {
                banner = banner
                    .child(form_field(
                        "Username",
                        self.remote_inputs.cred_username.clone(),
                    ))
                    .child(form_field(
                        "Password or token (session only)",
                        self.remote_inputs.cred_password.clone(),
                    ))
                    .child(form_field(
                        "SSH key path",
                        self.remote_inputs.cred_ssh_key.clone(),
                    ));
            }
            banner
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(compact_button(
                            "remote-cred-continue",
                            "Continue".to_string(),
                            busy,
                            false,
                            entity.clone(),
                            |view, window, cx| {
                                let handle = window_handle_of(window);
                                view.resume_pending_remote_op(handle, cx);
                            },
                        ))
                        .child(compact_button(
                            "remote-cred-cancel",
                            "Cancel".to_string(),
                            busy,
                            false,
                            entity.clone(),
                            |view, _w, cx| view.cancel_pending_remote_op(cx),
                        )),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };
        let prompt_active = remote.pending_op.is_some() && remote.form == RemoteForm::Credentials;
        let prompt_section = if prompt_active {
            div().px_2().pt_2().child(prompt_banner).into_any_element()
        } else {
            div().into_any_element()
        };

        // Sync graph: fills every spare pixel between the fixed header
        // and footer and scrolls internally, so it stays visible at
        // all times.
        let graph_element = render_sync_graph(sync.as_ref(), remote.selected_remote.as_deref());
        let graph = div()
            .id("remote-graph-scroll")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.remote_scroll)
            .p_2()
            .child(div().flex().flex_col().gap_3().child(graph_element));

        let remote_dropdown = self.render_remote_dropdown(cx, &entity);
        let profile_dropdown = self.render_profile_dropdown(cx, &entity);
        let footer = self.render_profile_footer(cx, &entity);

        div()
            .relative()
            .flex()
            .flex_col()
            .w(px(theme::REMOTE_SIDEBAR_WIDTH))
            .h_full()
            .min_h_0()
            .border_l_1()
            .border_color(theme::border_color())
            .bg(theme::surface())
            .child(header)
            .child(actions)
            .child(prompt_section)
            .child(graph)
            .child(remote_dropdown)
            .child(profile_dropdown)
            .child(footer)
            .into_any_element()
    }

    /// Remote selector popover anchored under the header trigger.
    /// Selecting a remote closes it; Settings opens the modal popup.
    fn render_remote_dropdown(
        &self,
        _cx: &mut Context<Self>,
        entity: &Entity<AppView>,
    ) -> AnyElement {
        if !self.state.remote.remote_dropdown_open {
            return div().into_any_element();
        }
        let remote = &self.state.remote;
        let busy = remote.op_running.is_some() || self.state.busy;
        let mut card = popover_card("remote-dropdown-card")
            .absolute()
            .top(px(58.))
            .left(px(8.))
            .right(px(8.));
        if remote.remotes.is_empty() {
            card = card.child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No remotes configured."),
            );
        } else {
            let selected_name = remote.selected_remote.clone();
            for (index, remote) in remote.remotes.iter().enumerate() {
                let is_selected = selected_name.as_deref() == Some(remote.name.as_str());
                let subtitle = remote
                    .url
                    .as_deref()
                    .map(crate::git::remote::redact_url)
                    .unwrap_or_else(|| "(no fetch URL)".to_string());
                let name = remote.name.clone();
                let row = div()
                    .id(("remote-dd-item", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_BUTTON))
                    .child(if is_selected {
                        svg()
                            .path("icons/check.svg")
                            .size(px(14.))
                            .text_color(theme::accent())
                            .into_any_element()
                    } else {
                        div().w(px(14.)).into_any_element()
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .text_color(theme::text_primary())
                                    .child(remote.name.clone()),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                                    .text_color(theme::text_muted())
                                    .child(subtitle),
                            ),
                    );
                let row = finish_button(
                    row,
                    busy,
                    theme::soft_button_color(true, false, busy),
                    theme::soft_button_color(false, true, busy),
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.select_remote(name.clone(), cx);
                        cx.stop_propagation();
                    }),
                );
                card = card.child(row);
            }
        }
        let settings_name = "remote-dd-settings".to_string();
        let settings_row = div()
            .id("remote-dd-settings")
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .w_full()
            .px_2()
            .py_1()
            .rounded(px(theme::RADIUS_BUTTON))
            .child(
                svg()
                    .path("icons/gear.svg")
                    .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                    .text_color(theme::text_muted()),
            )
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_primary())
                    .child(settings_name),
            );
        let settings_row = finish_button(
            settings_row,
            busy,
            theme::soft_button_color(true, false, busy),
            theme::soft_button_color(false, true, busy),
            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.open_remote_settings(cx);
                cx.stop_propagation();
            }),
        );
        card.child(div().h(px(1.)).w_full().bg(theme::menu_divider()))
            .child(settings_row)
            .into_any_element()
    }

    /// Profile footer pinned at the bottom of the Remote panel:
    /// circular initials avatar, name + email and the account
    /// switcher chevron.
    fn render_profile_footer(
        &self,
        _cx: &mut Context<Self>,
        entity: &Entity<AppView>,
    ) -> AnyElement {
        let remote = &self.state.remote;
        let busy = remote.op_running.is_some() || self.state.busy;
        let identity = &remote.identity;
        let name = identity
            .name
            .clone()
            .unwrap_or_else(|| "Not configured".to_string());
        let email = identity
            .email
            .clone()
            .unwrap_or_else(|| "Add a git identity".to_string());
        let initials = identity_initials(identity.name.as_deref(), identity.email.as_deref());
        let (avatar_bg, avatar_fg) = match &identity.email {
            Some(email) => theme::identity_avatar_colors(email),
            None => (theme::disabled_surface(), theme::text_muted()),
        };
        let chevron = icon_button(
            "remote-profile-toggle",
            "icons/chevron-down.svg",
            busy,
            entity.clone(),
            |view, _w, cx| {
                view.toggle_profile_dropdown(cx);
                cx.stop_propagation();
            },
        );
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .p_2()
            .border_t_1()
            .border_color(theme::border_color())
            .child(identity_avatar(
                &initials,
                avatar_bg,
                avatar_fg,
                theme::PROFILE_AVATAR_SIZE,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_primary())
                            .child(name),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .text_color(theme::text_muted())
                            .child(email),
                    ),
            )
            .child(with_button_tooltip(chevron, "Switch account"))
            .into_any_element()
    }

    /// Account switcher popover anchored above the profile footer.
    fn render_profile_dropdown(
        &self,
        _cx: &mut Context<Self>,
        entity: &Entity<AppView>,
    ) -> AnyElement {
        if !self.state.remote.profile_dropdown_open {
            return div().into_any_element();
        }
        let remote = &self.state.remote;
        let busy = remote.op_running.is_some() || self.state.busy;
        let current = remote.identity.as_profile();
        let matching =
            RemoteState::matching_profile(&remote.identity, &self.identity_profiles).cloned();
        let mut card = popover_card("profile-dropdown-card")
            .absolute()
            .bottom(px(56.))
            .left(px(8.))
            .right(px(8.))
            .child(
                div()
                    .px_2()
                    .pt_1()
                    .text_size(px(theme::TEXT_SIZE_SECTION))
                    .text_color(theme::text_muted())
                    .child("SWITCH ACCOUNT"),
            );
        // The current repository identity, when it is not a saved preset.
        if let Some(current_profile) = &current
            && matching.is_none()
        {
            let row = profile_dropdown_row(
                ("remote-profile-current", 0usize),
                current_profile,
                true,
                "Current repository",
                busy,
                entity,
                |view, _w, cx| {
                    view.state.remote.profile_dropdown_open = false;
                    cx.notify();
                },
            );
            card = card.child(row);
        }
        if self.identity_profiles.is_empty() && current.is_none() {
            card = card.child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No saved accounts yet."),
            );
        }
        for (index, profile) in self.identity_profiles.iter().enumerate() {
            let is_current = current.as_ref() == Some(profile);
            let row_profile = profile.clone();
            let click_profile = profile.clone();
            let row = profile_dropdown_row(
                ("remote-profile-item", index),
                &row_profile,
                is_current,
                if is_current { "Current repository" } else { "" },
                busy,
                entity,
                move |view, _w, cx| view.switch_identity_profile(click_profile.clone(), cx),
            );
            card = card.child(row);
        }
        card.child(div().h(px(1.)).w_full().bg(theme::menu_divider()))
            .child(popover_action_row(
                "remote-profile-add",
                "Add account…",
                busy,
                entity,
                |view, _w, cx| {
                    view.open_profile_settings_add(cx);
                    cx.stop_propagation();
                },
            ))
            .child(popover_action_row(
                "remote-profile-manage",
                "Manage accounts…",
                busy,
                entity,
                |view, _w, cx| {
                    view.open_profile_settings_current(cx);
                    cx.stop_propagation();
                },
            ))
            .into_any_element()
    }

    /// Remote Settings modal: reorderable remote list, add/edit/rename/
    /// remove forms and the selected remote's credential settings.
    pub(crate) fn render_remote_settings_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.remote.remote_settings_open {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let remote = &self.state.remote;
        let busy = remote.op_running.is_some() || self.state.busy;
        let selected = remote.selected_info().cloned();

        let mut rows = div().flex().flex_col().gap_1();
        if remote.remotes.is_empty() {
            rows = rows.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No remotes configured yet. Add one below."),
            );
        }
        let remote_count = remote.remotes.len();
        let selected_name = remote.selected_remote.clone();
        for (index, remote) in remote.remotes.iter().enumerate() {
            let is_selected = selected_name.as_deref() == Some(remote.name.as_str());
            let url_text = remote
                .url
                .as_deref()
                .map(crate::git::remote::redact_url)
                .unwrap_or_else(|| "(no fetch URL)".to_string());
            let mut details = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .text_color(theme::text_primary())
                                .child(remote.name.clone()),
                        )
                        .when(is_selected, |this| {
                            this.child(
                                svg()
                                    .path("icons/check.svg")
                                    .size(px(14.))
                                    .text_color(theme::accent()),
                            )
                        }),
                )
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_muted())
                        .child(url_text),
                );
            if let Some(push_url) = remote.push_url.as_deref() {
                details = details.child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_muted())
                        .child(format!(
                            "Push: {}",
                            crate::git::remote::redact_url(push_url)
                        )),
                );
            }
            let edit_name = remote.name.clone();
            let rename_name = remote.name.clone();
            let remove_name = remote.name.clone();
            let row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .w_full()
                .p_2()
                .rounded(px(theme::RADIUS_ROW))
                .bg(if is_selected {
                    theme::accent_badge_tint()
                } else {
                    theme::row_background()
                })
                .border_1()
                .border_color(if is_selected {
                    theme::accent()
                } else {
                    theme::row_border()
                })
                .child(details)
                .child(icon_button(
                    ("remote-move-up", index),
                    "icons/arrow-up.svg",
                    busy || index == 0,
                    entity.clone(),
                    move |view, _w, cx| view.move_remote_by(index, true, cx),
                ))
                .child(icon_button(
                    ("remote-move-down", index),
                    "icons/arrow-down.svg",
                    busy || index + 1 >= remote_count,
                    entity.clone(),
                    move |view, _w, cx| view.move_remote_by(index, false, cx),
                ))
                .child(compact_button(
                    ("remote-edit", index),
                    "Edit".to_string(),
                    busy,
                    false,
                    entity.clone(),
                    move |view, _w, cx| view.open_edit_remote_named(edit_name.clone(), cx),
                ))
                .child(compact_button(
                    ("remote-rename", index),
                    "Rename".to_string(),
                    busy,
                    false,
                    entity.clone(),
                    move |view, _w, cx| view.open_rename_remote_named(rename_name.clone(), cx),
                ))
                .child(compact_button(
                    ("remote-remove", index),
                    "Remove".to_string(),
                    busy,
                    true,
                    entity.clone(),
                    move |view, window, cx| {
                        view.select_remote(remove_name.clone(), cx);
                        view.remove_selected_remote(window, cx);
                    },
                ));
            rows = rows.child(row);
        }

        let forms = render_remote_forms(self, cx, &entity);
        let add_button = if remote.form != RemoteForm::AddRemote {
            compact_button(
                "remote-add-remote",
                "Add remote".to_string(),
                busy,
                false,
                entity.clone(),
                |view, _w, cx| view.open_add_remote_form(cx),
            )
            .into_any_element()
        } else {
            div().into_any_element()
        };

        // Credential settings for the selected remote. The password
        // field lives here while this popup is open (and in the panel
        // prompt banner otherwise) — never in both trees at once.
        let credentials = if let Some(info) = &selected {
            let pref = self.remote_preference();
            let selected_url = info.url.clone().unwrap_or_default();
            let auth_label = crate::git::remote::auth_kind_label(
                &selected_url,
                remote.has_credential_helper,
                pref.as_ref(),
            );
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section_label(&format!(
                    "CREDENTIALS — {}",
                    info.name.to_uppercase()
                )))
                .child(sync_detail_row("Authentication", auth_label))
                .child(form_field(
                    "Username",
                    self.remote_inputs.cred_username.clone(),
                ))
                .child(form_field(
                    "Password or token (session only)",
                    self.remote_inputs.cred_password.clone(),
                ))
                .child(form_field(
                    "SSH key path",
                    self.remote_inputs.cred_ssh_key.clone(),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(compact_button(
                            "remote-cred-save",
                            "Save settings".to_string(),
                            busy,
                            false,
                            entity.clone(),
                            |view, _w, cx| view.save_credential_settings(cx),
                        ))
                        .child(compact_button(
                            "remote-cred-clear",
                            "Clear saved".to_string(),
                            busy,
                            false,
                            entity.clone(),
                            |view, _w, cx| view.clear_credential_settings(cx),
                        )),
                )
                .into_any_element()
        } else {
            div()
                .text_size(px(theme::TEXT_SIZE_BODY))
                .text_color(theme::text_muted())
                .child("Select a remote to configure credentials.")
                .into_any_element()
        };

        let error_banner = match &remote.error {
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

        let body = div()
            .id("remote-settings-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .gap_2()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.remote_settings_scroll)
            .child(error_banner)
            .child(section_label("REMOTES"))
            .child(rows)
            .child(add_button)
            .child(forms)
            .child(credentials);
        let card = popup_card(theme::REMOTE_SETTINGS_WIDTH)
            .max_h(px(theme::SETTINGS_POPUP_MAX_HEIGHT))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .text_color(theme::text_primary())
                            .child("Remote settings"),
                    )
                    .child(compact_button(
                        "remote-settings-close",
                        "Close".to_string(),
                        false,
                        false,
                        entity.clone(),
                        |view, _w, cx| view.close_remote_settings(cx),
                    )),
            )
            .child(body);
        modal_overlay(entity, card.into_any_element(), |view, cx| {
            view.close_remote_settings(cx);
        })
    }

    /// Manage Account modal: account dropdown at the top, the loaded
    /// account's editable detail section below it (avatar initials
    /// left, name and email text boxes right), and a Done/Save footer
    /// pinned bottom-right. Save (green, with Discard changes to its
    /// left) appears only once the draft differs from its baseline;
    /// while dirty, account switching is disabled until the user
    /// saves or discards.
    pub(crate) fn render_profile_settings_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.remote.profile_settings_open {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let remote = &self.state.remote;
        let busy = remote.op_running.is_some() || self.state.busy;
        let dirty = remote.profile_draft_dirty();
        let rows_disabled = busy || dirty;
        let current = remote.identity.as_profile();
        let matching =
            RemoteState::matching_profile(&remote.identity, &self.identity_profiles).cloned();
        let draft_name = remote.profile_draft_name.clone();
        let draft_email = remote.profile_draft_email.clone();
        // Avatar colors for a draft email: stable email-derived color
        // once an email exists, otherwise the random color assigned
        // when a new account's name was first typed, else neutral.
        let random_avatar = remote
            .profile_draft_avatar_color_index
            .map(theme::repo_avatar_color_at);
        let avatar_colors_for = |email: &str| -> (gpui::Rgba, gpui::Rgba) {
            if !email.trim().is_empty() {
                theme::identity_avatar_colors(email)
            } else if remote.profile_draft_is_new {
                random_avatar.unwrap_or((theme::disabled_surface(), theme::text_muted()))
            } else {
                (theme::disabled_surface(), theme::text_muted())
            }
        };

        // Account dropdown trigger, mirroring the remote selector in
        // the panel header: avatar, name + email, chevron.
        let (trigger_name, trigger_subtitle, trigger_initials, trigger_email) =
            if remote.profile_draft_is_new {
                (
                    "Add account".to_string(),
                    "Not saved yet".to_string(),
                    identity_initials(Some(&draft_name), Some(&draft_email)),
                    draft_email.clone(),
                )
            } else if let Some(profile) = &remote.profile_draft_original {
                (
                    profile.name.clone(),
                    profile.email.clone(),
                    identity_initials(Some(&profile.name), Some(&profile.email)),
                    profile.email.clone(),
                )
            } else if let Some(baseline) = &remote.profile_draft_baseline {
                let name = if baseline.name.trim().is_empty() {
                    "Current repository".to_string()
                } else {
                    baseline.name.clone()
                };
                let subtitle = if baseline.email.trim().is_empty() {
                    "Current repository".to_string()
                } else {
                    baseline.email.clone()
                };
                (
                    name,
                    subtitle,
                    identity_initials(Some(&baseline.name), Some(&baseline.email)),
                    baseline.email.clone(),
                )
            } else {
                (
                    "No account selected".to_string(),
                    "Select or add an account".to_string(),
                    "?".to_string(),
                    String::new(),
                )
            };
        let (trigger_bg, trigger_fg) = avatar_colors_for(&trigger_email);
        let dropdown_open = remote.profile_account_dropdown_open;
        let trigger = finish_button(
            div()
                .id("remote-profile-account-trigger")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .h(px(theme::REMOTE_DROPDOWN_TRIGGER_HEIGHT))
                .px_2()
                .rounded(px(theme::RADIUS_BUTTON))
                .bg(theme::soft_button_color(false, false, busy))
                .border_1()
                .border_color(if dropdown_open {
                    theme::accent()
                } else {
                    theme::border_color()
                })
                .child(identity_avatar(
                    &trigger_initials,
                    trigger_bg,
                    trigger_fg,
                    28.,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .text_color(theme::text_primary())
                                .child(trigger_name),
                        )
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme::TEXT_SIZE_BUTTON))
                                .text_color(theme::text_muted())
                                .child(trigger_subtitle),
                        ),
                )
                .child(
                    svg()
                        .path("icons/chevron-down.svg")
                        .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                        .text_color(theme::text_muted()),
                ),
            busy,
            theme::soft_button_color(true, false, busy),
            theme::soft_button_color(false, true, busy),
            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.toggle_profile_account_dropdown(cx);
                cx.stop_propagation();
            }),
        );

        // Account dropdown list, expanded in flow below the trigger
        // (the modal body scrolls, so an absolute popover would be
        // clipped and painted under the detail section). Checkmark
        // marks the loaded baseline account; switching is disabled
        // while the draft has unsaved edits.
        let account_dropdown = if dropdown_open {
            let mut card = popover_card("profile-account-dropdown-card").w_full();
            if let Some(current_profile) = &current
                && matching.is_none()
            {
                let checked = remote.profile_draft_baseline.as_ref() == Some(current_profile)
                    && remote.profile_draft_original.is_none()
                    && !remote.profile_draft_is_new;
                let row = profile_dropdown_row(
                    "remote-profile-account-current",
                    current_profile,
                    checked,
                    "Current repository",
                    rows_disabled,
                    &entity,
                    |view, _w, cx| {
                        if !view.state.remote.profile_draft_dirty() {
                            view.load_current_identity_into_editor(cx);
                        }
                        cx.stop_propagation();
                    },
                );
                card = card.child(row);
            }
            if self.identity_profiles.is_empty() && current.is_none() {
                card = card.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_muted())
                        .child("No saved accounts yet."),
                );
            }
            for (index, profile) in self.identity_profiles.iter().enumerate() {
                let checked = remote.profile_draft_original.as_ref() == Some(profile);
                let subtitle = if current.as_ref() == Some(profile) {
                    "Current repository"
                } else {
                    ""
                };
                let click_profile = profile.clone();
                let row = profile_dropdown_row(
                    ("remote-profile-account-item", index),
                    profile,
                    checked,
                    subtitle,
                    rows_disabled,
                    &entity,
                    move |view, _w, cx| view.edit_identity_profile(click_profile.clone(), cx),
                );
                card = card.child(row);
            }
            card.child(div().h(px(1.)).w_full().bg(theme::menu_divider()))
                .child(popover_action_row(
                    "remote-profile-account-add",
                    "Add account…",
                    rows_disabled,
                    &entity,
                    |view, _w, cx| {
                        if !view.state.remote.profile_draft_dirty() {
                            view.open_profile_settings_add(cx);
                        }
                        cx.stop_propagation();
                    },
                ))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        // Editable detail section for the loaded account, modeled on
        // the panel footer: initials avatar left, name and email in
        // text boxes right. Hidden until an account is selected or a
        // new one is being added (no baseline loaded).
        let detail = if remote.profile_draft_baseline.is_some() {
            let initials = identity_initials(Some(&draft_name), Some(&draft_email));
            let (avatar_bg, avatar_fg) = avatar_colors_for(&draft_email);
            let mut section = div().flex().flex_col().gap_1().w_full().child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .p_2()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(identity_avatar(
                        &initials,
                        avatar_bg,
                        avatar_fg,
                        theme::PROFILE_AVATAR_SIZE,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(self.remote_inputs.profile_name.clone())
                            .child(self.remote_inputs.profile_email.clone()),
                    ),
            );
            if !remote.profile_draft_is_new
                && let Some(original) = &remote.profile_draft_original
            {
                let delete_profile = original.clone();
                section = section.child(div().flex().flex_row().justify_end().w_full().child(
                    compact_button(
                        "remote-profile-delete-account",
                        "Delete account".to_string(),
                        rows_disabled,
                        true,
                        entity.clone(),
                        move |view, window, cx| {
                            view.delete_identity_profile(delete_profile.clone(), window, cx)
                        },
                    ),
                ));
            }
            section.into_any_element()
        } else {
            div().into_any_element()
        };

        // With no account selected (nothing loaded), offer starting a
        // new account at the bottom of the body instead of leaving an
        // empty detail area; the dropdown above still selects among
        // saved accounts.
        let add_account_button =
            if remote.profile_draft_baseline.is_none() && !remote.profile_draft_is_new {
                div()
                    .flex()
                    .flex_row()
                    .w_full()
                    .child(compact_button(
                        "remote-profile-add-first",
                        "Add account".to_string(),
                        busy,
                        false,
                        entity.clone(),
                        |view, _w, cx| view.open_profile_settings_add(cx),
                    ))
                    .into_any_element()
            } else {
                div().into_any_element()
            };

        // Footer pinned bottom-right: Done only while clean; green
        // Save with Discard changes to its left once dirty.
        let mut footer = div().flex().flex_row().gap_1().w_full().justify_end();
        if dirty {
            footer = footer.child(compact_button(
                "remote-profile-discard",
                "Discard changes".to_string(),
                busy,
                false,
                entity.clone(),
                |view, _w, cx| view.discard_profile_changes(cx),
            ));
            footer = footer.child(success_button(
                "remote-profile-save",
                "Save".to_string(),
                busy,
                entity.clone(),
                |view, _w, cx| view.save_identity_from_editor(cx),
            ));
        } else {
            footer = footer.child(compact_button(
                "remote-profile-done",
                "Done".to_string(),
                busy,
                false,
                entity.clone(),
                |view, _w, cx| view.close_profile_settings(cx),
            ));
        }

        let body = div()
            .id("remote-profile-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .gap_2()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.profile_settings_scroll)
            .child(trigger)
            .child(account_dropdown)
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(
                        "Accounts are saved only in FGCommit. Switching applies the name and email to this repository.",
                    ),
            )
            .child(detail)
            .child(add_account_button);
        let card = popup_card(theme::PROFILE_SETTINGS_WIDTH)
            .max_h(px(theme::SETTINGS_POPUP_MAX_HEIGHT))
            .child(
                div().flex().flex_row().items_center().gap_2().child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SIZE_TITLE))
                        .text_color(theme::text_primary())
                        .child("Manage Account"),
                ),
            )
            .child(body)
            .child(footer);
        modal_overlay(entity, card.into_any_element(), |view, cx| {
            view.close_profile_settings(cx);
        })
    }
}

/// Circular initials avatar used by the profile footer and presets.
fn identity_avatar(
    initials: &str,
    background: gpui::Rgba,
    foreground: gpui::Rgba,
    size: f32,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(size))
        .h(px(size))
        .rounded_full()
        .overflow_hidden()
        .bg(background)
        .text_color(foreground)
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .child(initials.to_string())
        .into_any_element()
}

/// Base style of the anchored popover cards (dropdowns). Clicks on
/// the card interior (padding, headers, disabled rows) stop here so
/// they never bubble to the root click-outside handler; item handlers
/// run first and close the dropdown themselves where required. The
/// card is stateful (`id`) because `on_click` lives on
/// `StatefulInteractiveElement`, not on plain `Div`.
fn popover_card(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .gap_1()
        .p_1()
        .rounded(px(theme::RADIUS_MENU))
        .bg(theme::context_menu_surface())
        .border_1()
        .border_color(theme::border_color())
        .shadow_md()
        .on_click(|_event, _window, cx| cx.stop_propagation())
}

/// Base style of a centered modal settings card.
fn popup_card(width: f32) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .w(px(width))
        .p_3()
        .rounded(px(theme::RADIUS_MENU))
        .bg(theme::context_menu_surface())
        .border_1()
        .border_color(theme::border_color())
        .shadow_md()
}

/// Full-window modal shell: invisible backdrop that dismisses on
/// click, with the card centered above it (stash editor pattern).
/// The card wrapper occludes the mouse so clicks inside the card
/// (dropdown triggers, text fields) never fall through the hit
/// test to the backdrop behind it; clicks outside the card still
/// reach the backdrop and dismiss.
fn modal_overlay(
    entity: Entity<AppView>,
    card: AnyElement,
    close: impl Fn(&mut AppView, &mut Context<AppView>) + 'static,
) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .child(overlay_backdrop(entity.clone(), close))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().occlude().child(card)),
        )
        .into_any_element()
}

/// Compact auto-width button for the Remote header, rows and popups.
fn compact_button<H>(
    id: impl Into<gpui::ElementId>,
    label: String,
    disabled: bool,
    danger: bool,
    entity: Entity<AppView>,
    on_click: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let (bg, hover_bg, pressed_bg, fg) = if danger {
        (
            theme::danger_button_color(false, false, disabled),
            theme::danger_button_color(true, false, disabled),
            theme::danger_button_color(false, true, disabled),
            theme::danger_button_text(false, false, disabled),
        )
    } else {
        (
            theme::soft_button_color(false, false, disabled),
            theme::soft_button_color(true, false, disabled),
            theme::soft_button_color(false, true, disabled),
            if disabled {
                theme::text_muted()
            } else {
                theme::text_primary()
            },
        )
    };
    let button = div()
        .id(id)
        .flex()
        .items_center()
        .px_2()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(bg)
        .border_1()
        .border_color(if danger {
            theme::danger_button_border()
        } else {
            theme::border_color()
        })
        .text_color(fg)
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .child(label);
    finish_button(
        button,
        disabled,
        hover_bg,
        pressed_bg,
        entity_handler(entity, move |view, _ev, window, cx| {
            on_click(view, window, cx)
        }),
    )
}

/// Green confirm button for the Remote popups (Manage Account Save).
fn success_button<H>(
    id: impl Into<gpui::ElementId>,
    label: String,
    disabled: bool,
    entity: Entity<AppView>,
    on_click: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let button = div()
        .id(id)
        .flex()
        .items_center()
        .px_2()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::success_button_color(false, false, disabled))
        .border_1()
        .border_color(theme::border_color())
        .text_color(theme::success_button_text(disabled))
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .child(label);
    finish_button(
        button,
        disabled,
        theme::success_button_color(true, false, disabled),
        theme::success_button_color(false, true, disabled),
        entity_handler(entity, move |view, _ev, window, cx| {
            on_click(view, window, cx)
        }),
    )
}

/// Square icon-only button for the Remote popups and footer.
fn icon_button<H>(
    id: impl Into<gpui::ElementId>,
    icon: &'static str,
    disabled: bool,
    entity: Entity<AppView>,
    on_click: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let fg = if disabled {
        theme::text_muted()
    } else {
        theme::text_primary()
    };
    let button = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(theme::ICON_BUTTON_SIZE))
        .h(px(theme::ICON_BUTTON_SIZE))
        .rounded(px(theme::RADIUS_ICON_BUTTON))
        .bg(theme::soft_button_color(false, false, disabled))
        .text_color(fg)
        .child(
            svg()
                .path(icon)
                .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                .text_color(fg),
        );
    finish_button(
        button,
        disabled,
        theme::soft_button_color(true, false, disabled),
        theme::soft_button_color(false, true, disabled),
        entity_handler(entity, move |view, _ev, window, cx| {
            on_click(view, window, cx)
        }),
    )
}

/// One account row inside the profile switcher dropdown.
fn profile_dropdown_row<H>(
    id: impl Into<gpui::ElementId>,
    profile: &IdentityProfile,
    is_current: bool,
    subtitle: &str,
    disabled: bool,
    entity: &Entity<AppView>,
    on_click: H,
) -> AnyElement
where
    H: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let initials = identity_initials(Some(&profile.name), Some(&profile.email));
    let (avatar_bg, avatar_fg) = theme::identity_avatar_colors(&profile.email);
    let mut text = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme::TEXT_SIZE_BODY))
                .text_color(theme::text_primary())
                .child(profile.name.clone()),
        )
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_muted())
                .child(profile.email.clone()),
        );
    if !subtitle.is_empty() {
        text = text.child(
            div()
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .text_color(theme::text_muted())
                .child(subtitle.to_string()),
        );
    }
    let row = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .w_full()
        .px_2()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .child(if is_current {
            svg()
                .path("icons/check.svg")
                .size(px(14.))
                .text_color(theme::accent())
                .into_any_element()
        } else {
            div().w(px(14.)).into_any_element()
        })
        .child(identity_avatar(&initials, avatar_bg, avatar_fg, 28.))
        .child(text);
    finish_button(
        row,
        disabled,
        theme::soft_button_color(true, false, disabled),
        theme::soft_button_color(false, true, disabled),
        entity_handler(entity.clone(), move |view, _ev, window, cx| {
            on_click(view, window, cx)
        }),
    )
    .into_any_element()
}

/// Simple text action row inside the profile switcher dropdown.
fn popover_action_row<H>(
    id: &'static str,
    label: &str,
    disabled: bool,
    entity: &Entity<AppView>,
    on_click: H,
) -> AnyElement
where
    H: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let row = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .px_2()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .text_size(px(theme::TEXT_SIZE_BODY))
        .text_color(theme::text_primary())
        .child(label.to_string());
    finish_button(
        row,
        disabled,
        theme::soft_button_color(true, false, disabled),
        theme::soft_button_color(false, true, disabled),
        entity_handler(entity.clone(), move |view, _ev, window, cx| {
            on_click(view, window, cx)
        }),
    )
    .into_any_element()
}

pub(crate) fn window_handle_of(window: &mut Window) -> Option<WindowHandle<AppView>> {
    window.window_handle().downcast::<AppView>()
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

/// Display label of the tracked remote branch (`<remote>/<branch>`),
/// taken from the sync graph's remote ref so a branch tracking a
/// differently named upstream branch reads correctly.
fn sync_remote_label(sync: &crate::git::remote::SyncGraph) -> String {
    if let Some(short) = sync
        .remote_ref
        .as_deref()
        .and_then(|remote_ref| remote_ref.strip_prefix("refs/remotes/"))
    {
        return short.to_string();
    }
    match (&sync.remote_name, &sync.local_branch) {
        (Some(remote), Some(branch)) => format!("{remote}/{branch}"),
        (Some(remote), None) => remote.clone(),
        _ => "(no remote branch)".to_string(),
    }
}

fn sync_status_text(sync: &crate::git::remote::SyncGraph) -> String {
    match sync.state {
        SyncStateKind::NoRemotes => {
            "No remotes configured. Add a remote to fetch, pull and push.".to_string()
        }
        SyncStateKind::Detached => "Detached HEAD: switch to a branch to synchronize.".to_string(),
        SyncStateKind::Unborn => "Unborn branch: make a first commit to synchronize.".to_string(),
        SyncStateKind::NoRemoteBranch => format!(
            "No remote branch {} yet. Push to create it and set the upstream.",
            sync_remote_label(sync)
        ),
        SyncStateKind::UpToDate => format!("Up to date with {}.", sync_remote_label(sync)),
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
    let remote_label = sync_remote_label(sync);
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
            "remote-form-cancel",
            "Cancel".to_string(),
            false,
            false,
            entity_handler(cancel_entity, move |view, _ev, _w, cx| {
                view.close_remote_form(cx);
            }),
        ))
        .into_any_element()
}

fn render_remote_forms(
    view: &AppView,
    _cx: &mut Context<AppView>,
    entity: &Entity<AppView>,
) -> AnyElement {
    let busy = view.state.busy || view.state.remote.op_running.is_some();
    match view.state.remote.form {
        RemoteForm::None | RemoteForm::Credentials => div().into_any_element(),
        RemoteForm::AddRemote => form_shell(
            "Add remote",
            vec![
                form_field("Name", view.remote_inputs.remote_name.clone()),
                form_field("Fetch URL", view.remote_inputs.remote_url.clone()),
                form_field(
                    "Push URL (optional)",
                    view.remote_inputs.remote_push_url.clone(),
                ),
                form_buttons(entity, "remote-add-save", "Add remote", busy, |view, cx| {
                    view.submit_add_remote(cx);
                }),
            ],
        ),
        RemoteForm::EditRemote => {
            let name = view
                .state
                .remote
                .selected_remote
                .clone()
                .unwrap_or_default();
            form_shell(
                &format!("Edit remote \"{name}\""),
                vec![
                    form_field("Fetch URL", view.remote_inputs.remote_url.clone()),
                    form_field(
                        "Push URL (optional, blank clears)",
                        view.remote_inputs.remote_push_url.clone(),
                    ),
                    form_buttons(
                        entity,
                        "remote-edit-save",
                        "Save changes",
                        busy,
                        |view, cx| {
                            view.submit_edit_remote(cx);
                        },
                    ),
                ],
            )
        }
        RemoteForm::RenameRemote => form_shell(
            "Rename remote",
            vec![
                form_field("New name", view.remote_inputs.rename_name.clone()),
                form_buttons(entity, "remote-rename-save", "Rename", busy, |view, cx| {
                    view.submit_rename_remote(cx);
                }),
            ],
        ),
    }
}

/// Header toggle for the Remote panel, shown immediately left of the
/// Repositories toggle. Accent-filled while the panel is open.
pub(crate) fn remote_toggle_button(open: bool) -> Stateful<gpui::Div> {
    let foreground = if open {
        theme::text_on_light_accent()
    } else {
        theme::text_primary()
    };
    div()
        .id("toggle-remote-sidebar")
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
                .path("icons/remote.svg")
                .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                .text_color(foreground),
        )
}
