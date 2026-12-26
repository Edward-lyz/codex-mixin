//! Track which edits a completed CLI save covered, without retaining secrets.

#[derive(Default)]
pub(super) struct Edits {
    revision: u64,
    saved: u64,
    cookie_edit: u64,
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

    pub(super) fn finish_save(&mut self, submitted: u64, ok: bool, clear_cookie: impl FnOnce()) {
        if !ok || submitted < self.saved {
            return;
        }
        self.saved = submitted;
        // A later name edit keeps the form dirty but must not retain the
        // submitted cookie. A later cookie edit belongs to the next save.
        if self.cookie_edit <= submitted {
            clear_cookie();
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
