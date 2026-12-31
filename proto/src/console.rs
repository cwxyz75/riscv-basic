//! The console control protocol (S4-SPEC section 8): what the owner of a terminal (the shell) asks the console server, and what the
//! server tells it. The server holds no process: a key's signal goes to the terminal's foreground group through the process server
//! (`crate::pid::ttysig`, SGN10).

use crate::{new_buf, Enc};
use crate::{rd_u16, rd_u32};
use falloc::{FVec, NoMemory};

/// Terminal modes, the window size and events (USER-VIEW-SPEC section 9, step UV4).
pub const OP_SET_MODE: u16 = 3;
pub const OP_GET_MODE: u16 = 4;
pub const OP_SET_SIZE: u16 = 5;
pub const OP_GET_SIZE: u16 = 6;
pub const OP_QUERY_SIZE: u16 = 7;
/// (Operations 1, 2, 8 and 9 were the foreground set of process handles, which SGN10 retired: they are not used again.)
/// `Mode` flags (the termios essentials): `ICANON` edits and delivers whole lines in the terminal server; `ECHO` echoes
/// input; `ISIG` makes Ctrl-C, Ctrl-\\ and Ctrl-Z signals to the terminal's foreground group instead of bytes. Cooked is all three; raw is none (bytes are delivered as they arrive, escape sequences
/// included); cbreak is `ECHO | ISIG`.
pub mod mode {
    pub const ICANON: u8 = 1;
    pub const ECHO: u8 = 2;
    pub const ISIG: u8 = 4;
    pub const ALL: u8 = 7;
    pub const COOKED: u8 = ALL;
    pub const RAW: u8 = 0;
    pub const CBREAK: u8 = ECHO | ISIG;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Set the terminal mode (`mode` flags).
    SetMode(u8),
    /// Reply value: the mode flags.
    GetMode,
    /// Set the window size (the owner knows it: a backend that reports it, or a user who said so).
    SetSize { cols: u16, rows: u16 },
    /// Reply value: `cols | rows << 16`.
    GetSize,
    /// Ask the host terminal how big it is (a cursor-position query on the serial line); the answer arrives later as
    /// [`Event::Resize`].
    QuerySize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    TooShort,
    BadOp,
    /// Handle count does not match the operation.
    BadHandles,
}

pub fn encode(txid: u32, c: Control) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_into(out, txid, c))
}

/// [`encode`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_into(out: &mut FVec<u8>, txid: u32, c: Control) -> Result<(), NoMemory> {
    let (op, arg) = match c {
        Control::SetMode(m) => (OP_SET_MODE, u16::from(m)),
        Control::GetMode => (OP_GET_MODE, 0),
        Control::SetSize { .. } => (OP_SET_SIZE, 0),
        Control::GetSize => (OP_GET_SIZE, 0),
        Control::QuerySize => (OP_QUERY_SIZE, 0),
    };
    let size = matches!(c, Control::SetSize { .. });
    let mut e = Enc::new(out, 8 + if size { 4 } else { 0 })?;
    e.u32(txid).u16(op).u16(arg);
    if let Control::SetSize { cols, rows } = c {
        e.u16(cols).u16(rows);
    }
    e.done()
}

/// Decode a control message that arrived with `nhandles` handles.
pub fn decode(b: &[u8], nhandles: usize) -> Result<(u32, Control), ControlError> {
    if b.len() < 8 {
        return Err(ControlError::TooShort);
    }
    let txid = rd_u32(b, 0).ok_or(ControlError::TooShort)?;
    let op = rd_u16(b, 4).ok_or(ControlError::TooShort)?;
    let arg = rd_u16(b, 6).ok_or(ControlError::TooShort)?;
    let want_len = if op == OP_SET_SIZE { 12 } else { 8 };
    if b.len() != want_len {
        return Err(ControlError::TooShort);
    }
    // only `SetMode` uses the argument; everywhere else it is reserved and zero
    if arg != 0 && op != OP_SET_MODE {
        return Err(ControlError::BadOp);
    }
    let c = match op {
        OP_SET_MODE | OP_GET_MODE | OP_SET_SIZE | OP_GET_SIZE | OP_QUERY_SIZE if nhandles != 0 => {
            return Err(ControlError::BadHandles)
        }
        OP_SET_MODE => {
            if arg > u16::from(mode::ALL) {
                return Err(ControlError::BadOp);
            }
            Control::SetMode(arg as u8)
        }
        OP_GET_MODE => Control::GetMode,
        OP_SET_SIZE => {
            let cols = rd_u16(b, 8).ok_or(ControlError::TooShort)?;
            let rows = rd_u16(b, 10).ok_or(ControlError::TooShort)?;
            if cols == 0 || rows == 0 {
                return Err(ControlError::BadOp);
            }
            Control::SetSize { cols, rows }
        }
        OP_GET_SIZE => Control::GetSize,
        OP_QUERY_SIZE => Control::QuerySize,
        _ => return Err(ControlError::BadOp),
    };
    Ok((txid, c))
}

/// The server's reply to a control message: `txid:u32, status:i32` (0 = done).
pub fn encode_reply(txid: u32, status: i32) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(&reply_bytes(txid, status))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(out: &mut FVec<u8>, txid: u32, status: i32) -> Result<(), NoMemory> {
    out.try_reserve_exact(8)?;
    out.try_extend_from_slice(&reply_bytes(txid, status))
}

/// The bytes of [`encode_reply`], with no allocation.
pub fn reply_bytes(txid: u32, status: i32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..8].copy_from_slice(&status.to_le_bytes());
    b
}

pub fn decode_reply(b: &[u8]) -> Option<(u32, i32)> {
    if b.len() != 8 {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32))
}

/// The reply to `GetMode` and `GetSize`: `txid:u32, status:i32, value:u32`.
pub fn encode_reply_value(txid: u32, status: i32, value: u32) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(&reply_value_bytes(txid, status, value))
}

/// [`encode_reply_value`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_value_into(
    out: &mut FVec<u8>,
    txid: u32,
    status: i32,
    value: u32,
) -> Result<(), NoMemory> {
    out.try_reserve_exact(12)?;
    out.try_extend_from_slice(&reply_value_bytes(txid, status, value))
}

/// The bytes of [`encode_reply_value`], with no allocation.
pub fn reply_value_bytes(txid: u32, status: i32, value: u32) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0..8].copy_from_slice(&reply_bytes(txid, status));
    b[8..12].copy_from_slice(&value.to_le_bytes());
    b
}

pub fn decode_reply_value(b: &[u8]) -> Option<(u32, i32, u32)> {
    if b.len() != 12 {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, rd_u32(b, 8)?))
}

/// The txid of an event: never a request's (the owner's requests count up from 1).
pub const EVENT_TXID: u32 = 0xFFFF_FFFF;

/// What the terminal tells its owner unasked. What must not be lost is a user signal bit on the owner's end of the control channel
/// (`object_signal_peer`, which is never refused and never full; the owner clears its bits): [`owner`]. The **window size**
/// changing is a message ([`Event::Resize`]), of which only the latest matters.
pub mod owner {
    /// INTR was typed with `ISIG` on. The foreground group has had its SIGINT: this is for an owner that is editing a line or
    /// running code of its own.
    pub const INTERRUPT: u32 = 1 << 24;
    /// The escape key: the owner ends its foreground job, whatever group it is in by now.
    pub const ESCAPE: u32 = 1 << 25;
    /// The backend is gone (hung up, or the serial line closed).
    pub const HANGUP: u32 = 1 << 26;
    /// The `INTERRUPT` set with this was not echoed (`ECHO` off): an owner that reports the key is the one to show `^C`.
    pub const SILENT: u32 = 1 << 27;
    /// QUIT and SUSP were typed with `ISIG` on. The foreground group has had its signal: these are for an owner that is still starting
    /// that group, whose members placed since have not.
    pub const QUIT: u32 = 1 << 28;
    pub const SUSPEND: u32 = 1 << 29;
    pub const ALL: u32 = INTERRUPT | ESCAPE | HANGUP | SILENT | QUIT | SUSPEND;
}

/// What the terminal writes to its owner on the control channel, unasked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Resize { cols: u16, rows: u16 },
}

pub fn encode_event(e: Event) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_event_into(out, e))
}

/// [`encode_event`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_event_into(out: &mut FVec<u8>, e: Event) -> Result<(), NoMemory> {
    out.try_extend_from_slice(&event_bytes(e))
}

/// The bytes of [`encode_event`], with no allocation.
pub fn event_bytes(e: Event) -> [u8; 10] {
    let Event::Resize { cols, rows } = e;
    let (kind, a, b) = (1u16, cols, rows);
    let mut m = [0u8; 10];
    m[0..4].copy_from_slice(&EVENT_TXID.to_le_bytes());
    m[4..6].copy_from_slice(&kind.to_le_bytes());
    m[6..8].copy_from_slice(&a.to_le_bytes());
    m[8..10].copy_from_slice(&b.to_le_bytes());
    m
}

/// `None` for anything that is not an event (a reply, a malformed message).
pub fn decode_event(b: &[u8]) -> Option<Event> {
    if b.len() != 10 || rd_u32(b, 0)? != EVENT_TXID {
        return None;
    }
    let (kind, a, c) = (rd_u16(b, 4)?, rd_u16(b, 6)?, rd_u16(b, 8)?);
    match (kind, a, c) {
        (1, cols, rows) if cols != 0 && rows != 0 => Some(Event::Resize { cols, rows }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_control_takes_a_handle_and_the_retired_operations_are_refused() {
        for c in [
            Control::SetMode(mode::RAW),
            Control::GetMode,
            Control::GetSize,
            Control::QuerySize,
        ] {
            let m = encode(7, c).unwrap();
            assert_eq!(decode(&m, 0), Ok((7, c)));
            assert_eq!(decode(&m, 1), Err(ControlError::BadHandles));
        }
        for op in [1u8, 2, 8, 9] {
            for handles in [0, 1] {
                assert_eq!(
                    decode(&[7, 0, 0, 0, op, 0, 0, 0], handles),
                    Err(ControlError::BadOp),
                    "{op}"
                );
            }
        }
    }

    #[test]
    fn malformed_control_messages_are_errors() {
        let m = encode(1, Control::GetMode).unwrap().to_vec();
        for n in 0..m.len() {
            assert_eq!(decode(&m[..n], 0), Err(ControlError::TooShort));
        }
        let mut long = m.clone();
        long.push(0);
        assert_eq!(decode(&long, 0), Err(ControlError::TooShort));
        let mut bad_op = m.clone();
        bad_op[4] = 99;
        assert_eq!(decode(&bad_op, 0), Err(ControlError::BadOp));
        let mut reserved = m;
        reserved[6] = 1;
        assert_eq!(decode(&reserved, 0), Err(ControlError::BadOp));
    }

    #[test]
    fn decode_never_panics_on_any_mutation() {
        let base = encode(0x0102_0304, Control::GetMode).unwrap().to_vec();
        for i in 0..base.len() {
            for v in 0..=255u8 {
                let mut m = base.clone();
                m[i] = v;
                for nh in [0usize, 1, 16, 17] {
                    let _ = decode(&m, nh);
                }
            }
        }
        for n in 0..32 {
            let _ = decode(&std::vec![0xa5u8; n], 1);
        }
    }

    #[test]
    fn reply_round_trip() {
        assert_eq!(decode_reply(&encode_reply(5, -3).unwrap()), Some((5, -3)));
        assert_eq!(decode_reply(&[0; 7]), None);
        assert_eq!(decode_reply(&[0; 9]), None);
    }

    #[test]
    fn the_terminal_controls_round_trip_with_goldens() {
        assert_eq!(
            encode(3, Control::SetMode(mode::RAW)).unwrap().to_vec(),
            [3, 0, 0, 0, 3, 0, 0, 0]
        );
        assert_eq!(
            encode(3, Control::SetMode(mode::COOKED)).unwrap().to_vec(),
            [3, 0, 0, 0, 3, 0, 7, 0]
        );
        assert_eq!(
            decode(&encode(3, Control::SetMode(mode::CBREAK)).unwrap(), 0),
            Ok((3, Control::SetMode(6)))
        );
        assert_eq!(
            encode(4, Control::GetMode).unwrap().to_vec(),
            [4, 0, 0, 0, 4, 0, 0, 0]
        );
        assert_eq!(
            encode(5, Control::QuerySize).unwrap().to_vec(),
            [5, 0, 0, 0, 7, 0, 0, 0]
        );
        let m = encode(
            6,
            Control::SetSize {
                cols: 132,
                rows: 43,
            },
        )
        .unwrap()
        .to_vec();
        assert_eq!(m, [6, 0, 0, 0, 5, 0, 0, 0, 132, 0, 43, 0]);
        assert_eq!(
            decode(&m, 0),
            Ok((
                6,
                Control::SetSize {
                    cols: 132,
                    rows: 43
                }
            ))
        );
        assert_eq!(
            decode(&encode(7, Control::GetSize).unwrap(), 0),
            Ok((7, Control::GetSize))
        );
        assert_eq!(
            decode(&encode(8, Control::GetMode).unwrap(), 0),
            Ok((8, Control::GetMode))
        );
        assert_eq!(
            decode(&encode(9, Control::QuerySize).unwrap(), 0),
            Ok((9, Control::QuerySize))
        );
    }

    #[test]
    fn the_terminal_controls_refuse_what_makes_no_sense() {
        // a mode with an undefined bit, a zero size, a handle where none belongs, a short or long SetSize
        assert_eq!(
            decode(&[1, 0, 0, 0, 3, 0, 8, 0], 0),
            Err(ControlError::BadOp)
        );
        assert_eq!(
            decode(
                &encode(1, Control::SetSize { cols: 0, rows: 5 }).unwrap(),
                0
            ),
            Err(ControlError::BadOp)
        );
        assert_eq!(
            decode(
                &encode(1, Control::SetSize { cols: 5, rows: 0 }).unwrap(),
                0
            ),
            Err(ControlError::BadOp)
        );
        assert_eq!(
            decode(&encode(1, Control::GetSize).unwrap(), 1),
            Err(ControlError::BadHandles)
        );
        let full = encode(1, Control::SetSize { cols: 5, rows: 5 })
            .unwrap()
            .to_vec();
        for n in 0..full.len() {
            assert!(decode(&full[..n], 0).is_err(), "{n}");
        }
        // the reserved argument is zero except in SetMode
        assert_eq!(
            decode(&[1, 0, 0, 0, 6, 0, 1, 0], 0),
            Err(ControlError::BadOp)
        );
        assert_eq!(
            decode(&[1, 0, 0, 0, 2, 0, 1, 0], 0),
            Err(ControlError::BadOp)
        );
    }

    #[test]
    fn value_replies_and_events() {
        let r = encode_reply_value(5, 0, 80 | 24 << 16).unwrap().to_vec();
        assert_eq!(r, [5, 0, 0, 0, 0, 0, 0, 0, 80, 0, 24, 0]);
        assert_eq!(decode_reply_value(&r), Some((5, 0, 80 | 24 << 16)));
        assert_eq!(decode_reply_value(&r[..8]), None);
        assert_eq!(
            decode_reply(&r),
            None,
            "a plain reply is exactly eight bytes"
        );
        // an event carries a txid no request has
        let rs = encode_event(Event::Resize {
            cols: 100,
            rows: 30,
        })
        .unwrap()
        .to_vec();
        assert_eq!(rs, [0xff, 0xff, 0xff, 0xff, 1, 0, 100, 0, 30, 0]);
        assert_eq!(
            decode_event(&rs),
            Some(Event::Resize {
                cols: 100,
                rows: 30
            })
        );
        for n in 0..rs.len() {
            assert_eq!(decode_event(&rs[..n]), None);
        }
        for retired in 2..=6 {
            assert_eq!(
                decode_event(&[0xff, 0xff, 0xff, 0xff, retired, 0, 0, 0, 0, 0]),
                None
            );
        }
        assert_eq!(
            decode_event(&encode_reply(5, 0).unwrap()),
            None,
            "a reply is not an event"
        );
        assert_eq!(
            decode_event(&[0xff, 0xff, 0xff, 0xff, 1, 0, 0, 0, 5, 0]),
            None,
            "a zero-width resize"
        );
        assert_eq!(
            decode_event(&[0xff, 0xff, 0xff, 0xff, 9, 0, 0, 0, 0, 0]),
            None
        );
    }
}

/// The backend provider's channel (UV7, USER-VIEW-SPEC section 9 item 8): a terminal's backend (the UART, an ssh server, a
/// test harness) attaches a new byte socket, lets go of the current one, or reports that its user hung up. A backend that
/// merely closes its socket is a **detach**; only `HANGUP` ends the session.
pub mod term {
    use crate::{new_buf, Enc};
    use falloc::{FVec, NoMemory};

    /// Attach the socket in the message's handle as the terminal's backend (the previous one, if any, is closed). The new
    /// backend is first sent the terminal's recent output, the screen state it missed.
    pub const OP_ATTACH: u16 = 1;
    /// Let go of the current backend without ending anything.
    pub const OP_DETACH: u16 = 2;
    /// The user hung up: the session's leader and the foreground group get SIGHUP (and SIGCONT where stopped), the owner gets
    /// `owner::HANGUP`, and the terminal ends when the owner lets go of the control channel (no grace timer).
    pub const OP_HANGUP: u16 = 3;

    pub fn encode(txid: u32, op: u16) -> Result<FVec<u8>, NoMemory> {
        new_buf(|out| encode_into(out, txid, op))
    }

    /// [`encode`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
    pub fn encode_into(out: &mut FVec<u8>, txid: u32, op: u16) -> Result<(), NoMemory> {
        let mut e = Enc::new(out, 8)?;
        e.u32(txid).u16(op).u16(0);
        e.done()
    }

    /// `(txid, op)` of a request carrying `nhandles` handles (one for an attach, none otherwise).
    pub fn decode(b: &[u8], nhandles: usize) -> Option<(u32, u16)> {
        if b.len() != 8 || b[6..8] != [0, 0] {
            return None;
        }
        let txid = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let op = u16::from_le_bytes([b[4], b[5]]);
        let want = match op {
            OP_ATTACH => 1,
            OP_DETACH | OP_HANGUP => 0,
            _ => return None,
        };
        (nhandles == want).then_some((txid, op))
    }
}
