/// Android AudioManager constants. A pending request also covers a temporary
/// interruption. Re-requesting while interrupted could steal the call's focus.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Released,
    Waiting,
    Playing,
}

#[derive(Default)]
pub struct Focus {
    id: i64,
    state: State,
}

impl Focus {
    pub fn request(&mut self, acquire: impl FnOnce(i64) -> i32) {
        if self.state != State::Released {
            return;
        }
        self.id = self.id.wrapping_add(1);
        self.state = match acquire(self.id) {
            1 => State::Playing, // AUDIOFOCUS_REQUEST_GRANTED
            2 => State::Waiting, // AUDIOFOCUS_REQUEST_DELAYED
            _ => State::Released,
        };
    }

    #[cfg(any(target_os = "android", test))]
    pub fn change(&mut self, id: i64, change: i32) {
        if id != self.id || self.state == State::Released {
            return;
        }
        self.state = match change {
            1 => State::Playing,       // GAIN
            -2 | -3 => State::Waiting, // LOSS_TRANSIENT, LOSS_TRANSIENT_CAN_DUCK
            -1 => State::Released,     // LOSS requires an explicit user restart
            _ => self.state,
        };
    }

    pub fn release(&mut self) -> bool {
        std::mem::take(&mut self.state) != State::Released
    }

    pub fn playing(&self) -> bool {
        self.state == State::Playing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ringing_then_call_resumes_once_without_stealing_focus() {
        let mut f = Focus::default();
        f.request(|_| 1);
        assert!(f.playing());
        f.change(1, -3);
        assert!(!f.playing());
        f.change(1, -2);
        f.request(|_| panic!("must wait for the call to end"));
        assert!(!f.playing());
        f.change(1, 1);
        assert!(f.playing());
    }

    #[test]
    fn manual_pause_and_permanent_loss_cancel_resume() {
        for permanent in [false, true] {
            let mut f = Focus::default();
            f.request(|_| 1);
            f.change(1, -2);
            if permanent {
                f.change(1, -1);
            } else {
                assert!(f.release());
            }
            f.change(1, 1);
            assert!(!f.playing());
            f.request(|_| 1);
            assert!(f.playing());
            f.change(1, -2);
            assert!(f.playing(), "stale callback from an older request");
        }
    }

    #[test]
    fn delayed_start_waits_for_gain_and_failed_request_is_retryable() {
        let mut f = Focus::default();
        f.request(|_| 0);
        assert!(!f.playing());
        f.request(|_| 2);
        f.change(1, 1);
        assert!(!f.playing());
        f.change(2, 1);
        assert!(f.playing());
    }
}
