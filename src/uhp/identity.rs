//! Lets the process that launched `uhp access` check that it still talks to
//! that helper. A loopback port is free again as soon as its owner exits, and
//! any user of the machine can then listen on it. The launcher therefore sends
//! nothing private until the other side proves that it knows a secret the
//! launcher wrote to the helper's stdin.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The first frame of a launcher's connection, with a nonce used only once.
pub(crate) fn challenge(nonce: &str) -> Value {
    json!({"type": "prove", "nonce": nonce})
}

/// What the helper answers to [`challenge`].
pub(crate) fn answer(secret: &str, nonce: &str) -> Value {
    let inner = Sha256::digest(format!("{secret}:{nonce}"));
    let proof = Sha256::digest(format!("{secret}:{inner:x}"));
    json!({"type": "proof", "proof": format!("{proof:x}")})
}

/// The nonce of a well-formed challenge.
pub(super) fn challenged(frame: &Value) -> Option<&str> {
    (frame.get("type")? == "prove")
        .then(|| frame.get("nonce")?.as_str())?
        .filter(|nonce| crate::terminal::backend::valid_id(nonce))
}
