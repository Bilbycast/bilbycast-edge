//! Whether an idle SDI port's "no signal" is an answer (#170).
//!
//! `IDeckLinkStatus` needs no open handle, so the status poller
//! ([`super::status`]) reads every port on a card. Not every card gives an
//! idle port a real answer, though. The original DeckLink Quad reports
//! `signal_locked: false` and no detected raster for a port with no open
//! capture whatever is plugged into it, and the same cable reads locked the
//! moment a capture opens the port. Passed through, that `false` is a
//! confident "no signal" the card never measured, and an operator walking a
//! source along the breakout sees nothing on any connector.
//!
//! The device name cannot tell the cards apart: a DeckLink Quad 2 enumerates
//! as `DeckLink Quad (n)` as well, and its idle ports do report (bilby-z440).
//! What differs is the record the card returns for an idle port. The Quad 2
//! answers the ancillary input lock and the PCIe link on every port, held or
//! not; the original Quad answers none of the three on an idle one. So an idle
//! port's `false` is trusted only from a record as full as the one verified to
//! carry a real "no signal". With any of those three unanswered the `false`
//! is withheld, and [`SignalStatusUnavailable::IdlePort`] says why. That errs
//! towards "unknown" on any card whose idle record has not been seen: an
//! unknown sends nobody to the rack, a false "no signal" does.
//!
//! Plain std + serde, compiled under `cfg(any(test, feature = "sdi-decklink"))`
//! like [`super::nodes`], so the default `cargo test` exercises the rule
//! although only the `sdi-decklink` build's poller calls it.

use serde::Serialize;

/// Why a port's `signal_locked` is absent when the card did give an answer,
/// on the wire as `sdi_devices[].signal_status_unavailable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalStatusUnavailable {
    /// No process holds the port, and the card's record for it is thinner than
    /// one verified to say "no signal". Inferred from what the record leaves
    /// out, not measured: true of the original Quad, which reports signal only
    /// while a capture has the port open, and assumed of any card not yet seen
    /// that leaves a field out.
    IdlePort,
}

/// The fields of one port's status record that decide whether its
/// `signal_locked` can be believed. Each is `None` where the card did not
/// answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortRecord {
    pub busy: Option<bool>,
    pub signal_locked: Option<bool>,
    pub ancillary_locked: Option<bool>,
    pub pcie_link_speed: Option<i32>,
    pub pcie_link_width: Option<i32>,
}

/// `signal_locked` as reported to the manager, and why it is absent when the
/// edge withheld the card's own answer.
///
/// Only a `false` on a port the card says nobody holds (`busy: false`) is ever
/// withheld. A port held open — by this edge or another process — reports as
/// the card gives it, and so does one whose busy state the card does not
/// report, because the rule needs to know the port is idle before it calls it
/// idle. A `true` is always an answer.
pub fn reported_signal(r: &PortRecord) -> (Option<bool>, Option<SignalStatusUnavailable>) {
    let idle = r.busy == Some(false);
    let full_record = r.ancillary_locked.is_some()
        && r.pcie_link_speed.is_some()
        && r.pcie_link_width.is_some();
    if idle && r.signal_locked == Some(false) && !full_record {
        return (None, Some(SignalStatusUnavailable::IdlePort));
    }
    (r.signal_locked, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An idle port on the original DeckLink Quad with a live 1080i50 source
    /// patched (#170): no ancillary lock, no PCIe link, and a `false`.
    fn original_quad_idle() -> PortRecord {
        PortRecord {
            busy: Some(false),
            signal_locked: Some(false),
            ..PortRecord::default()
        }
    }

    /// An idle port on the Quad 2 on bilby-z440 with nothing patched, as its
    /// health reported it (`docs/qa/fleet-snapshot-20260803` in the manager):
    /// the same name shape as the original Quad's, and a full record.
    fn quad2_idle_unpatched() -> PortRecord {
        PortRecord {
            busy: Some(false),
            signal_locked: Some(false),
            ancillary_locked: Some(false),
            pcie_link_speed: Some(2),
            pcie_link_width: Some(4),
        }
    }

    #[test]
    fn an_idle_port_that_cannot_answer_is_unknown_not_no_signal() {
        assert_eq!(
            reported_signal(&original_quad_idle()),
            (None, Some(SignalStatusUnavailable::IdlePort))
        );
    }

    #[test]
    fn the_quad_2_keeps_its_idle_no_signal() {
        assert_eq!(reported_signal(&quad2_idle_unpatched()), (Some(false), None));
        let locked = PortRecord {
            signal_locked: Some(true),
            ancillary_locked: Some(true),
            ..quad2_idle_unpatched()
        };
        assert_eq!(reported_signal(&locked), (Some(true), None));
    }

    /// A port with an open capture reports exactly what the card says, on
    /// either card: there the flag is a measurement.
    #[test]
    fn a_busy_port_reports_as_the_card_gives_it() {
        for signal in [Some(false), Some(true), None] {
            let held = PortRecord {
                busy: Some(true),
                signal_locked: signal,
                ..original_quad_idle()
            };
            assert_eq!(reported_signal(&held), (signal, None), "{signal:?}");
        }
    }

    /// A record missing only some of what the Quad 2 answers is not one that
    /// has been seen to carry a real "no signal", so it is unknown too.
    #[test]
    fn any_gap_in_the_idle_record_is_enough_to_withhold_the_false() {
        let full = quad2_idle_unpatched();
        let gaps = [
            PortRecord {
                ancillary_locked: None,
                ..full
            },
            PortRecord {
                pcie_link_speed: None,
                ..full
            },
            PortRecord {
                pcie_link_width: None,
                ..full
            },
            PortRecord {
                pcie_link_speed: None,
                pcie_link_width: None,
                ..full
            },
        ];
        for r in gaps {
            assert_eq!(
                reported_signal(&r),
                (None, Some(SignalStatusUnavailable::IdlePort)),
                "{r:?}"
            );
        }
    }

    #[test]
    fn only_a_false_on_a_port_known_to_be_idle_is_withheld() {
        // A thin idle record that does say locked is an answer.
        let locked = PortRecord {
            signal_locked: Some(true),
            ..original_quad_idle()
        };
        assert_eq!(reported_signal(&locked), (Some(true), None));
        // The card said nothing: nothing to withhold, and no reason to give.
        let silent = PortRecord {
            signal_locked: None,
            ..original_quad_idle()
        };
        assert_eq!(reported_signal(&silent), (None, None));
        // Without a busy answer the port is not known to be idle.
        let unknown_busy = PortRecord {
            busy: None,
            ..original_quad_idle()
        };
        assert_eq!(reported_signal(&unknown_busy), (Some(false), None));
        // A device that refused status entirely.
        assert_eq!(reported_signal(&PortRecord::default()), (None, None));
    }

    #[test]
    fn the_reason_is_snake_case_on_the_wire() {
        assert_eq!(
            serde_json::to_value(SignalStatusUnavailable::IdlePort).unwrap(),
            serde_json::json!("idle_port")
        );
    }
}
