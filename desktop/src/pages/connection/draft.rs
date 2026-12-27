//! Track which edits a completed CLI save covered, without retaining secrets.

#[derive(Default)]
pub(super) struct Edits {
    revision: u64,
    saved: u64,
    cookie_edit: u64,
    committed_workspace: Option<bool>,
}

impl Edits {
    pub(super) fn changed(&mut self) {
        self.revision += 1;
    }

    pub(super) fn cookie_changed(&mut self) {
        self.changed();
        self.cookie_edit = self.revision;
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.revision != self.saved
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    // A retained form is initialized from provider list. After a successful
    // Go save its own receipt is newer than that list, which refreshes separately.
    pub(super) fn saved_workspace(&self, listed: bool) -> bool {
        self.committed_workspace.unwrap_or(listed)
    }

    pub(super) fn accept_fresh_listing(&mut self) {
        self.committed_workspace = None;
    }

    pub(super) fn finish_save(
        &mut self,
        submitted: u64,
        ok: bool,
        go_workspace: Option<bool>,
        reset_cookie: impl FnOnce(bool),
    ) {
        if !ok || submitted < self.saved {
            return;
        }
        self.saved = submitted;
        if let Some(present) = go_workspace {
            self.committed_workspace = Some(present);
            // Reset the input's undo history even when its newer text must survive.
            reset_cookie(self.cookie_edit > submitted);
        }
    }
}

pub(super) fn billing_args(
    args: &mut Vec<String>,
    saved_workspace: bool,
    workspace: String,
    attach_cookie: impl FnOnce(&mut Vec<String>),
) {
    if workspace.is_empty() && saved_workspace {
        args.extend([
            "--clear-quota-workspace-id".to_owned(),
            "--clear-quota-auth-cookie".to_owned(),
        ]);
        return;
    }
    if !workspace.is_empty() {
        args.extend(["--quota-workspace-id".to_owned(), workspace]);
    }
    attach_cookie(args);
}
