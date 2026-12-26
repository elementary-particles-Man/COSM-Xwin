//! ICCCM / EWMH window-type and state atom mappings plus X11 selection `TARGETS` <-> MIME helpers.

use crate::X11WindowKind;

pub const MAX_SELECTION_TARGETS: usize = 64;

pub fn ewmh_window_type_atom(kind: X11WindowKind) -> &'static str {
    match kind {
        X11WindowKind::Normal => "_NET_WM_WINDOW_TYPE_NORMAL",
        X11WindowKind::Dialog => "_NET_WM_WINDOW_TYPE_DIALOG",
        X11WindowKind::Utility => "_NET_WM_WINDOW_TYPE_UTILITY",
        X11WindowKind::Dock => "_NET_WM_WINDOW_TYPE_DOCK",
        X11WindowKind::Menu => "_NET_WM_WINDOW_TYPE_POPUP_MENU",
        X11WindowKind::Tooltip => "_NET_WM_WINDOW_TYPE_TOOLTIP",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum X11WmState {
    Modal,
    Sticky,
    MaximizedVert,
    MaximizedHorz,
    Shaded,
    Hidden,
    Fullscreen,
    Above,
    Below,
    DemandsAttention,
    Focused,
}

impl X11WmState {
    pub fn as_ewmh_atom(self) -> &'static str {
        match self {
            Self::Modal => "_NET_WM_STATE_MODAL",
            Self::Sticky => "_NET_WM_STATE_STICKY",
            Self::MaximizedVert => "_NET_WM_STATE_MAXIMIZED_VERT",
            Self::MaximizedHorz => "_NET_WM_STATE_MAXIMIZED_HORZ",
            Self::Shaded => "_NET_WM_STATE_SHADED",
            Self::Hidden => "_NET_WM_STATE_HIDDEN",
            Self::Fullscreen => "_NET_WM_STATE_FULLSCREEN",
            Self::Above => "_NET_WM_STATE_ABOVE",
            Self::Below => "_NET_WM_STATE_BELOW",
            Self::DemandsAttention => "_NET_WM_STATE_DEMANDS_ATTENTION",
            Self::Focused => "_NET_WM_STATE_FOCUSED",
        }
    }

    pub fn from_ewmh_atom(atom: &str) -> Option<Self> {
        match atom {
            "_NET_WM_STATE_MODAL" => Some(Self::Modal),
            "_NET_WM_STATE_STICKY" => Some(Self::Sticky),
            "_NET_WM_STATE_MAXIMIZED_VERT" => Some(Self::MaximizedVert),
            "_NET_WM_STATE_MAXIMIZED_HORZ" => Some(Self::MaximizedHorz),
            "_NET_WM_STATE_SHADED" => Some(Self::Shaded),
            "_NET_WM_STATE_HIDDEN" => Some(Self::Hidden),
            "_NET_WM_STATE_FULLSCREEN" => Some(Self::Fullscreen),
            "_NET_WM_STATE_ABOVE" => Some(Self::Above),
            "_NET_WM_STATE_BELOW" => Some(Self::Below),
            "_NET_WM_STATE_DEMANDS_ATTENTION" => Some(Self::DemandsAttention),
            "_NET_WM_STATE_FOCUSED" => Some(Self::Focused),
            _ => None,
        }
    }
}

pub fn x11_target_to_mime(target: &str) -> Option<&'static str> {
    match target {
        "UTF8_STRING" | "text/plain;charset=utf-8" => Some("text/plain;charset=utf-8"),
        "STRING" | "TEXT" | "text/plain" => Some("text/plain"),
        "image/png" => Some("image/png"),
        "text/uri-list" => Some("text/uri-list"),
        "text/html" => Some("text/html"),
        _ => None,
    }
}

pub fn mime_to_x11_target(mime: &str) -> Option<&'static str> {
    match mime {
        "text/plain;charset=utf-8" => Some("UTF8_STRING"),
        "text/plain" => Some("STRING"),
        "image/png" => Some("image/png"),
        "text/uri-list" => Some("text/uri-list"),
        "text/html" => Some("text/html"),
        _ => None,
    }
}

pub fn advertise_targets_from_mimes(mimes: &[&str]) -> Vec<&'static str> {
    let mut targets: Vec<&'static str> =
        Vec::with_capacity(usize::min(mimes.len() + 2, MAX_SELECTION_TARGETS));
    targets.push("TARGETS");
    targets.push("MULTIPLE");

    for mime in mimes {
        if targets.len() >= MAX_SELECTION_TARGETS {
            break;
        }
        if let Some(target) = mime_to_x11_target(mime) {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }

    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewmh_window_type_and_state_roundtrip() {
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Normal), "_NET_WM_WINDOW_TYPE_NORMAL");
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Dialog), "_NET_WM_WINDOW_TYPE_DIALOG");
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Utility), "_NET_WM_WINDOW_TYPE_UTILITY");
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Dock), "_NET_WM_WINDOW_TYPE_DOCK");
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Menu), "_NET_WM_WINDOW_TYPE_POPUP_MENU");
        assert_eq!(ewmh_window_type_atom(X11WindowKind::Tooltip), "_NET_WM_WINDOW_TYPE_TOOLTIP");

        for state in [
            X11WmState::Modal,
            X11WmState::Sticky,
            X11WmState::MaximizedVert,
            X11WmState::MaximizedHorz,
            X11WmState::Shaded,
            X11WmState::Hidden,
            X11WmState::Fullscreen,
            X11WmState::Above,
            X11WmState::Below,
            X11WmState::DemandsAttention,
            X11WmState::Focused,
        ] {
            assert_eq!(X11WmState::from_ewmh_atom(state.as_ewmh_atom()), Some(state));
        }
        assert_eq!(X11WmState::from_ewmh_atom("_NET_WM_STATE_UNKNOWN"), None);
    }

    #[test]
    fn selection_target_mime_mapping_and_cap() {
        assert_eq!(x11_target_to_mime("UTF8_STRING"), Some("text/plain;charset=utf-8"));
        assert_eq!(x11_target_to_mime("STRING"), Some("text/plain"));
        assert_eq!(x11_target_to_mime("TEXT"), Some("text/plain"));
        assert_eq!(x11_target_to_mime("image/png"), Some("image/png"));
        assert_eq!(x11_target_to_mime("text/uri-list"), Some("text/uri-list"));
        assert_eq!(x11_target_to_mime("text/html"), Some("text/html"));
        assert_eq!(x11_target_to_mime("unknown"), None);

        assert_eq!(mime_to_x11_target("text/plain;charset=utf-8"), Some("UTF8_STRING"));
        assert_eq!(mime_to_x11_target("text/plain"), Some("STRING"));
        assert_eq!(mime_to_x11_target("image/png"), Some("image/png"));
        assert_eq!(mime_to_x11_target("text/uri-list"), Some("text/uri-list"));
        assert_eq!(mime_to_x11_target("text/html"), Some("text/html"));
        assert_eq!(mime_to_x11_target("application/octet-stream"), None);

        let targets = advertise_targets_from_mimes(&[
            "text/plain",
            "text/plain;charset=utf-8",
            "text/plain",
            "image/png",
            "application/octet-stream",
        ]);
        assert_eq!(targets, vec!["TARGETS", "MULTIPLE", "STRING", "UTF8_STRING", "image/png"]);
    }
}
