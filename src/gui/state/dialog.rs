use super::*;

/// What is currently shown in the dialog layer. At most one dialog of a
/// given kind: a new request resolves the previous one with its default
/// answer (`false` / `None`) before replacing it.
pub enum DialogState {
    /// Close-confirmation (Cancel / Minimize / Exit + remember switch).
    Close,
    /// Dirty-draft confirmation. `SwitchProfile`, `Exit` and `Apply` all
    /// offer Save / Discard / Cancel (Save is executed by the awaiting
    /// caller before retrying) — see the shell dialog rendering.
    DirtyConfirm {
        profile: String,
        intent: DirtyIntent,
        reply: oneshot::Sender<crate::core::contracts::ui::DirtyOutcome>,
    },
    /// D3: assigning resets this zone's non-default rules (Replace / Cancel).
    ReplaceApp {
        zone_label: String,
        reply: oneshot::Sender<bool>,
    },
    /// Generic single-line prompt (profile rename/duplicate/create, …).
    Prompt {
        title: String,
        state: gpui_kit::Entity<gpui_kit::component::input::InputState>,
        reply: oneshot::Sender<Option<String>>,
    },
    /// Generic confirmation (delete profile, wizard replace, …).
    Confirm {
        title: String,
        description: String,
        confirm_label: String,
        destructive: bool,
        reply: oneshot::Sender<bool>,
    },
}

/// Owns the currently displayed modal dialog and its answer channel.
pub struct DialogService {
    pub current: Option<DialogState>,
}

impl DialogService {
    pub fn new() -> Self {
        Self { current: None }
    }

    pub fn has_open(&self) -> bool {
        self.current.is_some()
    }

    /// Dismiss the current dialog answering its default (`false` / `None`).
    pub fn resolve_all(&mut self) {
        match self.current.take() {
            Some(DialogState::DirtyConfirm { reply, .. }) => {
                let _ = reply.send(crate::core::contracts::ui::DirtyOutcome::Cancel);
            }
            Some(DialogState::ReplaceApp { reply, .. })
            | Some(DialogState::Confirm { reply, .. }) => {
                let _ = reply.send(false);
            }
            Some(DialogState::Prompt { reply, .. }) => {
                let _ = reply.send(None);
            }
            Some(DialogState::Close) | None => {}
        }
    }

    /// Show the close dialog.
    pub fn show_close(&mut self, cx: &mut Context<Self>) {
        self.resolve_all();
        self.current = Some(DialogState::Close);
        cx.notify();
    }

    /// Show the dirty-draft confirmation.
    pub fn show_dirty(
        &mut self,
        profile: String,
        intent: DirtyIntent,
        reply: oneshot::Sender<crate::core::contracts::ui::DirtyOutcome>,
        cx: &mut Context<Self>,
    ) {
        self.resolve_all();
        self.current = Some(DialogState::DirtyConfirm {
            profile,
            intent,
            reply,
        });
        cx.notify();
    }

    /// Show the D3 replace confirmation.
    pub fn show_replace(
        &mut self,
        zone_label: String,
        reply: oneshot::Sender<bool>,
        cx: &mut Context<Self>,
    ) {
        self.resolve_all();
        self.current = Some(DialogState::ReplaceApp { zone_label, reply });
        cx.notify();
    }

    /// Show a single-line prompt and return its answer receiver. The
    /// `InputState` is created before the dialog opens because builders may
    /// re-run.
    pub fn show_prompt(
        &mut self,
        title: &str,
        initial: &str,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Option<String>> {
        self.resolve_all();
        let initial = initial.to_string();
        let state = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).default_value(initial)
        });
        let (reply, reply_rx) = oneshot::channel();
        self.current = Some(DialogState::Prompt {
            title: title.to_string(),
            state,
            reply,
        });
        cx.notify();
        reply_rx
    }

    /// Show a generic confirmation.
    pub fn show_confirm(
        &mut self,
        title: &str,
        description: &str,
        confirm_label: &str,
        destructive: bool,
        reply: oneshot::Sender<bool>,
        cx: &mut Context<Self>,
    ) {
        self.resolve_all();
        self.current = Some(DialogState::Confirm {
            title: title.to_string(),
            description: description.to_string(),
            confirm_label: confirm_label.to_string(),
            destructive,
            reply,
        });
        cx.notify();
    }

    /// Answer a bool-reply dialog (`false` = cancel). A dirty-confirm
    /// answered this way maps `true` → Discard, `false` → Cancel.
    pub fn resolve_reply(&mut self, accept: bool, cx: &mut Context<Self>) {
        match self.current.take() {
            Some(DialogState::DirtyConfirm { reply, .. }) => {
                let _ = reply.send(if accept {
                    crate::core::contracts::ui::DirtyOutcome::Discard
                } else {
                    crate::core::contracts::ui::DirtyOutcome::Cancel
                });
            }
            Some(DialogState::ReplaceApp { reply, .. })
            | Some(DialogState::Confirm { reply, .. }) => {
                let _ = reply.send(accept);
            }
            Some(DialogState::Prompt { reply, .. }) => {
                let _ = reply.send(None);
            }
            Some(DialogState::Close) | None => {}
        }
        cx.notify();
    }

    /// Answer the dirty-confirm dialog.
    pub fn resolve_dirty(&mut self, discard: bool, cx: &mut Context<Self>) {
        self.resolve_reply(discard, cx);
    }

    /// Answer the dirty-confirm dialog with an explicit tri-state outcome
    /// (Save / Discard / Cancel) — used by the Apply intent, whose caller
    /// retries differently per choice.
    pub fn resolve_dirty_outcome(
        &mut self,
        outcome: crate::core::contracts::ui::DirtyOutcome,
        cx: &mut Context<Self>,
    ) {
        match self.current.take() {
            Some(DialogState::DirtyConfirm { reply, .. }) => {
                let _ = reply.send(outcome);
            }
            Some(DialogState::ReplaceApp { reply, .. })
            | Some(DialogState::Confirm { reply, .. }) => {
                let _ = reply.send(outcome.proceed());
            }
            Some(DialogState::Prompt { reply, .. }) => {
                let _ = reply.send(None);
            }
            Some(DialogState::Close) | None => {}
        }
        cx.notify();
    }

    /// Answer the exit dirty-confirm — but only if that exact dialog is
    /// still the current one. The Save & Exit button resolves asynchronously
    /// (after the worker Save reply), and by then the user may have
    /// cancelled or another dialog may have replaced this one; answering
    /// unconditionally would steal and mis-answer the replacement dialog.
    pub fn resolve_exit_confirm(&mut self, proceed: bool, cx: &mut Context<Self>) {
        if matches!(
            self.current,
            Some(DialogState::DirtyConfirm {
                intent: DirtyIntent::Exit,
                ..
            })
        ) {
            self.resolve_reply(proceed, cx);
        }
    }

    /// Answer and dismiss a prompt.
    pub fn resolve_prompt(&mut self, value: Option<String>, cx: &mut Context<Self>) {
        if let Some(DialogState::Prompt { reply, .. }) = self.current.take() {
            let _ = reply.send(value);
        }
        cx.notify();
    }
}

impl Default for DialogService {
    fn default() -> Self {
        Self::new()
    }
}
