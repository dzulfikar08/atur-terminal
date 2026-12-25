//! How a pull request's state looks wherever it is drawn: an icon with its
//! own shape and a tone, so the state never rests on colour alone. The checks
//! have their own icon and colour beside it.

use gpui::Hsla;
use muxy_protocol::PullRequestState;
use muxy_ui::icon::Icon;
use muxy_ui::theme::Theme;

/// Draft, open, merged and closed each have a shape of their own.
pub(crate) fn icon(state: PullRequestState) -> Icon {
    match state {
        PullRequestState::Draft => Icon::GitPullRequestDraft,
        PullRequestState::Merged => Icon::GitMerge,
        PullRequestState::Closed => Icon::GitPullRequestClosed,
        _ => Icon::GitPullRequest,
    }
}

/// Open is green, merged its own purple, closed red, a draft quiet. Failed
/// checks never change it: an open pull request is not a closed one.
pub(crate) fn tone(theme: &Theme, state: PullRequestState) -> Hsla {
    match state {
        PullRequestState::Open => theme.diff_add,
        PullRequestState::Draft => theme.fg_muted,
        PullRequestState::Merged => theme.syntax.keyword,
        PullRequestState::Closed => theme.danger,
        PullRequestState::Unrecognized(_) => theme.fg_dim,
    }
}
