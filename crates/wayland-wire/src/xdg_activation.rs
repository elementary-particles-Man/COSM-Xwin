use crate::{Result, WaylandObjectId, WireError};
use std::collections::{BTreeMap, HashMap};

/// Upper bound on outstanding unconsumed activation tokens to prevent unbounded growth.
pub const MAX_ISSUED_ACTIVATION_TOKENS: usize = 256;

#[derive(Debug, Clone, Default)]
pub struct PendingActivationToken {
    pub serial: Option<u32>,
    pub app_id: Option<String>,
    pub surface_id: Option<WaylandObjectId>,
    pub committed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedActivationToken {
    pub token: String,
    pub serial: Option<u32>,
    pub app_id: Option<String>,
    pub source_surface_id: Option<WaylandObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationRequest {
    pub target_surface_id: WaylandObjectId,
    pub token: IssuedActivationToken,
}

#[derive(Debug, Default)]
pub struct XdgActivationState {
    pub pending_tokens: HashMap<WaylandObjectId, PendingActivationToken>,
    pub issued_tokens: BTreeMap<String, IssuedActivationToken>,
    pub activation_requests: Vec<ActivationRequest>,
    next_token_seq: u64,
}

impl XdgActivationState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_token(&mut self, token_id: WaylandObjectId) {
        self.pending_tokens.insert(token_id, PendingActivationToken::default());
    }

    pub fn set_serial(&mut self, token_id: WaylandObjectId, serial: u32) -> Result<()> {
        let entry = self
            .pending_tokens
            .get_mut(&token_id)
            .ok_or(WireError::InvalidObjectId(token_id.0))?;
        if entry.committed {
            return Err(WireError::ProtocolError(
                "xdg_activation_token_v1 already committed".into(),
            ));
        }
        entry.serial = Some(serial);
        Ok(())
    }

    pub fn set_app_id(&mut self, token_id: WaylandObjectId, app_id: String) -> Result<()> {
        let entry = self
            .pending_tokens
            .get_mut(&token_id)
            .ok_or(WireError::InvalidObjectId(token_id.0))?;
        if entry.committed {
            return Err(WireError::ProtocolError(
                "xdg_activation_token_v1 already committed".into(),
            ));
        }
        entry.app_id = Some(app_id);
        Ok(())
    }

    pub fn set_surface(
        &mut self,
        token_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        let entry = self
            .pending_tokens
            .get_mut(&token_id)
            .ok_or(WireError::InvalidObjectId(token_id.0))?;
        if entry.committed {
            return Err(WireError::ProtocolError(
                "xdg_activation_token_v1 already committed".into(),
            ));
        }
        entry.surface_id = Some(surface_id);
        Ok(())
    }

    /// Commits a pending token object and returns the issued single-use token string.
    pub fn commit(&mut self, token_id: WaylandObjectId) -> Result<String> {
        let entry = self
            .pending_tokens
            .get_mut(&token_id)
            .ok_or(WireError::InvalidObjectId(token_id.0))?;
        if entry.committed {
            return Err(WireError::ProtocolError(
                "xdg_activation_token_v1 already committed".into(),
            ));
        }
        entry.committed = true;
        self.next_token_seq = self.next_token_seq.saturating_add(1);
        let token = format!("cosm-act-{:016x}", self.next_token_seq);
        while self.issued_tokens.len() >= MAX_ISSUED_ACTIVATION_TOKENS {
            let Some(oldest) = self.issued_tokens.keys().next().cloned() else {
                break;
            };
            self.issued_tokens.remove(&oldest);
        }
        let issued = IssuedActivationToken {
            token: token.clone(),
            serial: entry.serial,
            app_id: entry.app_id.clone(),
            source_surface_id: entry.surface_id,
        };
        self.issued_tokens.insert(token.clone(), issued);
        Ok(token)
    }

    pub fn destroy_token(&mut self, token_id: WaylandObjectId) -> Result<()> {
        self.pending_tokens.remove(&token_id).ok_or(WireError::InvalidObjectId(token_id.0))?;
        Ok(())
    }

    /// Consumes a valid issued token at most once; invalid/empty/reused tokens are ignored.
    pub fn activate(&mut self, token: &str, target_surface_id: WaylandObjectId) -> bool {
        if token.is_empty() {
            return false;
        }
        let Some(issued) = self.issued_tokens.remove(token) else {
            return false;
        };
        self.activation_requests.push(ActivationRequest { target_surface_id, token: issued });
        true
    }

    pub fn surface_destroyed(&mut self, surface_id: WaylandObjectId) {
        for pending in self.pending_tokens.values_mut() {
            if pending.surface_id == Some(surface_id) {
                pending.surface_id = None;
            }
        }
        self.issued_tokens.retain(|_, issued| issued.source_surface_id != Some(surface_id));
        self.activation_requests.retain(|req| req.target_surface_id != surface_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_single_use_and_rejects_unknown_or_empty() {
        let mut state = XdgActivationState::new();
        let tid = WaylandObjectId(40);
        let src = WaylandObjectId(10);
        let dst = WaylandObjectId(11);

        state.create_token(tid);
        state.set_serial(tid, 77).unwrap();
        state.set_app_id(tid, "org.example.app".into()).unwrap();
        state.set_surface(tid, src).unwrap();
        let token = state.commit(tid).unwrap();

        assert!(state.commit(tid).is_err());
        assert!(!state.activate("", dst));
        assert!(!state.activate("forged-token", dst));
        assert!(state.activate(&token, dst));
        assert!(!state.activate(&token, dst));
        assert_eq!(state.activation_requests.len(), 1);
        assert_eq!(state.activation_requests[0].target_surface_id, dst);
        assert_eq!(state.activation_requests[0].token.serial, Some(77));
    }

    #[test]
    fn issued_tokens_are_bounded() {
        let mut state = XdgActivationState::new();
        for i in 1..=(MAX_ISSUED_ACTIVATION_TOKENS as u32 + 10) {
            let tid = WaylandObjectId(100 + i);
            state.create_token(tid);
            state.commit(tid).unwrap();
            state.destroy_token(tid).unwrap();
        }
        assert_eq!(state.issued_tokens.len(), MAX_ISSUED_ACTIVATION_TOKENS);
    }

    #[test]
    fn surface_destroyed_clears_matching_issued_tokens() {
        let mut state = XdgActivationState::new();
        let tid = WaylandObjectId(50);
        let src = WaylandObjectId(20);
        state.create_token(tid);
        state.set_surface(tid, src).unwrap();
        let token = state.commit(tid).unwrap();
        state.surface_destroyed(src);
        assert!(!state.activate(&token, WaylandObjectId(21)));
    }
}
