use crate::{Result, WaylandObjectId, WireError};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    io::Read,
    time::{Duration, Instant},
};

/// Upper bound on outstanding unconsumed activation tokens to prevent unbounded growth.
pub const MAX_ISSUED_ACTIVATION_TOKENS: usize = 256;

/// Upper bound on queued activation requests awaiting compositor policy consumption.
pub const MAX_ACTIVATION_REQUESTS: usize = 256;

/// Lifetime for an unconsumed activation token before it expires automatically.
pub const ACTIVATION_TOKEN_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct PendingActivationToken {
    pub serial: Option<u32>,
    pub seat_id: Option<WaylandObjectId>,
    pub app_id: Option<String>,
    pub surface_id: Option<WaylandObjectId>,
    pub committed: bool,
}

#[derive(Debug, Clone)]
pub struct IssuedActivationToken {
    pub token: String,
    pub serial: Option<u32>,
    pub seat_id: Option<WaylandObjectId>,
    pub app_id: Option<String>,
    pub source_surface_id: Option<WaylandObjectId>,
    pub issued_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ActivationRequest {
    pub target_surface_id: WaylandObjectId,
    pub token: IssuedActivationToken,
}

#[derive(Debug, Default)]
pub struct XdgActivationState {
    pub pending_tokens: HashMap<WaylandObjectId, PendingActivationToken>,
    pub issued_tokens: BTreeMap<String, IssuedActivationToken>,
    pub activation_requests: VecDeque<ActivationRequest>,
}

fn generate_unpredictable_token() -> Result<String> {
    let mut entropy = [0u8; 16];
    let mut file = File::open("/dev/urandom")?;
    file.read_exact(&mut entropy)?;
    let mut out = String::with_capacity(9 + 32);
    out.push_str("cosm-act-");
    for byte in entropy {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

impl XdgActivationState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_token(&mut self, token_id: WaylandObjectId) {
        self.pending_tokens.insert(token_id, PendingActivationToken::default());
    }

    pub fn set_serial(
        &mut self,
        token_id: WaylandObjectId,
        serial: u32,
        seat_id: WaylandObjectId,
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
        entry.serial = Some(serial);
        entry.seat_id = Some(seat_id);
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

    pub fn prune_expired_at(&mut self, now: Instant) {
        self.issued_tokens
            .retain(|_, issued| now.saturating_duration_since(issued.issued_at) < ACTIVATION_TOKEN_TTL);
    }

    /// Commits a pending token object and returns an unpredictable single-use token string.
    pub fn commit(&mut self, token_id: WaylandObjectId) -> Result<String> {
        self.commit_at(token_id, Instant::now())
    }

    pub fn commit_at(&mut self, token_id: WaylandObjectId, now: Instant) -> Result<String> {
        self.prune_expired_at(now);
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
        let token = generate_unpredictable_token()?;
        while self.issued_tokens.len() >= MAX_ISSUED_ACTIVATION_TOKENS {
            let Some(oldest) = self
                .issued_tokens
                .iter()
                .min_by_key(|(_, issued)| issued.issued_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.issued_tokens.remove(&oldest);
        }
        let issued = IssuedActivationToken {
            token: token.clone(),
            serial: entry.serial,
            seat_id: entry.seat_id,
            app_id: entry.app_id.clone(),
            source_surface_id: entry.surface_id,
            issued_at: now,
        };
        self.issued_tokens.insert(token.clone(), issued);
        Ok(token)
    }

    pub fn destroy_token(&mut self, token_id: WaylandObjectId) -> Result<()> {
        self.pending_tokens.remove(&token_id).ok_or(WireError::InvalidObjectId(token_id.0))?;
        Ok(())
    }

    /// Consumes a valid unexpired issued token at most once; invalid/empty/expired/reused tokens are ignored.
    pub fn activate(&mut self, token: &str, target_surface_id: WaylandObjectId) -> bool {
        self.activate_at(token, target_surface_id, Instant::now())
    }

    pub fn activate_at(
        &mut self,
        token: &str,
        target_surface_id: WaylandObjectId,
        now: Instant,
    ) -> bool {
        self.prune_expired_at(now);
        if token.is_empty() {
            return false;
        }
        let Some(issued) = self.issued_tokens.remove(token) else {
            return false;
        };
        while self.activation_requests.len() >= MAX_ACTIVATION_REQUESTS {
            self.activation_requests.pop_front();
        }
        self.activation_requests.push_back(ActivationRequest { target_surface_id, token: issued });
        true
    }

    pub fn take_activation_requests(&mut self) -> Vec<ActivationRequest> {
        self.activation_requests.drain(..).collect()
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
    fn token_is_unpredictable_single_use_and_rejects_unknown_or_empty() {
        let mut state = XdgActivationState::new();
        let tid1 = WaylandObjectId(40);
        let tid2 = WaylandObjectId(41);
        let src = WaylandObjectId(10);
        let dst = WaylandObjectId(11);
        let seat = WaylandObjectId(3);

        state.create_token(tid1);
        state.set_serial(tid1, 77, seat).unwrap();
        state.set_app_id(tid1, "org.example.app".into()).unwrap();
        state.set_surface(tid1, src).unwrap();
        let token1 = state.commit(tid1).unwrap();

        state.create_token(tid2);
        let token2 = state.commit(tid2).unwrap();

        assert!(token1.starts_with("cosm-act-") && token1.len() == 41);
        assert_ne!(token1, token2);
        assert!(state.commit(tid1).is_err());
        assert!(!state.activate("", dst));
        assert!(!state.activate("forged-token", dst));
        assert!(state.activate(&token1, dst));
        assert!(!state.activate(&token1, dst));

        let consumed = state.take_activation_requests();
        assert_eq!(consumed.len(), 1);
        assert_eq!(consumed[0].target_surface_id, dst);
        assert_eq!(consumed[0].token.serial, Some(77));
        assert_eq!(consumed[0].token.seat_id, Some(seat));
        assert!(state.take_activation_requests().is_empty());
    }

    #[test]
    fn expired_tokens_are_rejected_and_pruned() {
        let mut state = XdgActivationState::new();
        let tid = WaylandObjectId(60);
        let t0 = Instant::now();
        state.create_token(tid);
        let token = state.commit_at(tid, t0).unwrap();
        assert!(!state.activate_at(
            &token,
            WaylandObjectId(21),
            t0 + ACTIVATION_TOKEN_TTL + Duration::from_secs(1),
        ));
        assert!(state.issued_tokens.is_empty());
    }

    #[test]
    fn issued_tokens_and_requests_are_bounded() {
        let mut state = XdgActivationState::new();
        let mut tokens = Vec::new();
        for i in 1..=(MAX_ISSUED_ACTIVATION_TOKENS as u32 + 10) {
            let tid = WaylandObjectId(100 + i);
            state.create_token(tid);
            tokens.push(state.commit(tid).unwrap());
            state.destroy_token(tid).unwrap();
        }
        assert_eq!(state.issued_tokens.len(), MAX_ISSUED_ACTIVATION_TOKENS);

        // Activation request queue is bounded.
        for i in 0..(MAX_ACTIVATION_REQUESTS + 5) {
            let tid = WaylandObjectId(1000 + i as u32);
            state.create_token(tid);
            let t = state.commit(tid).unwrap();
            assert!(state.activate(&t, WaylandObjectId(20)));
        }
        assert_eq!(state.activation_requests.len(), MAX_ACTIVATION_REQUESTS);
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
