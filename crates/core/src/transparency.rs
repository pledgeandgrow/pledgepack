//! Transparency-log inclusion checks for release artifacts (ROADMAP-2
//! goal 175).
//!
//! A release asset's Sigstore bundle (`<asset>.sigstore.json`, written by
//! `cosign sign-blob --bundle`) carries the transparency-log entry for the
//! asset's signature: the canonicalized entry body, its log index, and an
//! inclusion proof (audit path, tree size, root hash) with a checkpoint.
//! [`verify_bundle`] checks, offline:
//!
//! 1. the entry body names the artifact's sha256 (it is *this* file's entry);
//! 2. the RFC 6962 / RFC 9162 inclusion proof leads from the entry's leaf
//!    hash to the proof's root hash;
//! 3. the checkpoint is a C2SP signed note, signed with Ed25519 by a log in
//!    the trusted set, and states that same root hash and tree size.
//!
//! Without 3 a forged proof could invent its own root, so a checkpoint not
//! signed by a trusted log is refused. Trusted logs are
//! [`TRUSTED_LOGS`] plus `PLEDGE_TLOG_TRUSTED_KEYS` (`origin=base64key`,
//! comma separated; it can only add logs).

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

/// Logs whose checkpoints are trusted by default: `(origin, base64 Ed25519
/// public key)`. Filled with the log instance `release.yml` records into
/// when the first release is cut (goal 189); until then only logs added
/// with `PLEDGE_TLOG_TRUSTED_KEYS` are trusted.
pub const TRUSTED_LOGS: &[(&str, &str)] = &[];

/// Extra trusted logs for this process.
pub const TRUSTED_KEYS_ENV: &str = "PLEDGE_TLOG_TRUSTED_KEYS";

/// A trusted transparency log.
#[derive(Debug, Clone)]
pub struct TrustedLog {
    pub origin: String,
    pub key: VerifyingKey,
}

/// What a successful check established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InclusionReport {
    pub log_origin: String,
    pub log_index: u64,
    pub tree_size: u64,
}

/// [`TRUSTED_LOGS`] plus the logs named in `PLEDGE_TLOG_TRUSTED_KEYS`.
pub fn trusted_logs_from_env() -> Result<Vec<TrustedLog>> {
    let mut out = Vec::new();
    let extra = std::env::var(TRUSTED_KEYS_ENV).unwrap_or_default();
    let pairs = TRUSTED_LOGS
        .iter()
        .map(|(o, k)| (o.to_string(), k.to_string()))
        .chain(extra.split(',').filter(|s| !s.trim().is_empty()).map(|s| {
            let (o, k) = s.split_once('=').unwrap_or((s, ""));
            (o.trim().to_string(), k.trim().to_string())
        }));
    for (origin, key) in pairs {
        let bytes = B64
            .decode(&key)
            .with_context(|| format!("trusted log {origin}: key is not base64"))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow!("trusted log {origin}: an Ed25519 key is 32 bytes"))?;
        out.push(TrustedLog {
            origin,
            key: VerifyingKey::from_bytes(&arr)?,
        });
    }
    Ok(out)
}

/// RFC 6962 leaf hash.
pub fn leaf_hash(entry: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0u8]);
    h.update(entry);
    h.finalize().into()
}

/// RFC 6962 interior node hash.
pub fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([1u8]);
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// The root an inclusion proof leads to (RFC 9162 §2.1.3.2), or an error
/// when the proof's shape does not fit `index` and `size`.
pub fn root_from_inclusion_proof(
    index: u64,
    size: u64,
    leaf: [u8; 32],
    proof: &[[u8; 32]],
) -> Result<[u8; 32]> {
    if index >= size {
        bail!("log index {index} is outside a tree of size {size}");
    }
    let (mut f_n, mut s_n) = (index, size - 1);
    let mut r = leaf;
    for p in proof {
        if s_n == 0 {
            bail!("inclusion proof is longer than the tree allows");
        }
        if f_n & 1 == 1 || f_n == s_n {
            r = node_hash(p, &r);
            if f_n & 1 == 0 {
                while f_n & 1 == 0 && f_n != 0 {
                    f_n >>= 1;
                    s_n >>= 1;
                }
            }
        } else {
            r = node_hash(&r, p);
        }
        f_n >>= 1;
        s_n >>= 1;
    }
    if s_n != 0 {
        bail!("inclusion proof is shorter than the tree requires");
    }
    Ok(r)
}

/// A verified checkpoint: origin, tree size and root hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub origin: String,
    pub size: u64,
    pub root: [u8; 32],
}

/// C2SP key hash of an Ed25519 note key: SHA-256(name ‖ "\n" ‖ 0x01 ‖ key)[:4].
fn note_key_hash(name: &str, key: &VerifyingKey) -> [u8; 4] {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update(b"\n");
    h.update([0x01]);
    h.update(key.as_bytes());
    let d = h.finalize();
    [d[0], d[1], d[2], d[3]]
}

/// Verify a C2SP signed-note checkpoint against the trusted logs.
pub fn verify_checkpoint(note: &str, trusted: &[TrustedLog]) -> Result<Checkpoint> {
    let (body, sigs) = note
        .split_once("\n\n")
        .ok_or_else(|| anyhow!("checkpoint is not a signed note (no signature block)"))?;
    let body = format!("{body}\n");
    let mut lines = body.lines();
    let origin = lines.next().unwrap_or_default().to_string();
    let size: u64 = lines
        .next()
        .and_then(|l| l.parse().ok())
        .ok_or_else(|| anyhow!("checkpoint has no tree size"))?;
    let root: [u8; 32] = lines
        .next()
        .and_then(|l| B64.decode(l).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow!("checkpoint has no 32-byte root hash"))?;
    for line in sigs.lines() {
        let Some(rest) = line.strip_prefix("\u{2014} ") else {
            continue;
        };
        let Some((name, sig_b64)) = rest.rsplit_once(' ') else {
            continue;
        };
        let Ok(raw) = B64.decode(sig_b64) else {
            continue;
        };
        if raw.len() != 4 + 64 {
            continue;
        }
        for log in trusted
            .iter()
            .filter(|l| l.origin == name && l.origin == origin)
        {
            if raw[..4] != note_key_hash(name, &log.key) {
                continue;
            }
            let sig = Signature::from_slice(&raw[4..])?;
            if log.key.verify(body.as_bytes(), &sig).is_ok() {
                return Ok(Checkpoint { origin, size, root });
            }
        }
    }
    bail!("checkpoint for {origin} is not signed by a trusted transparency log")
}

fn b64_32(v: &serde_json::Value, what: &str) -> Result<[u8; 32]> {
    v.as_str()
        .and_then(|s| B64.decode(s).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow!("bundle: {what} is not a base64 32-byte hash"))
}

fn as_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// Check that `artifact` is recorded in a trusted transparency log, using
/// its Sigstore bundle (JSON).
pub fn verify_bundle(
    bundle_json: &str,
    artifact: &[u8],
    trusted: &[TrustedLog],
) -> Result<InclusionReport> {
    let b: serde_json::Value = serde_json::from_str(bundle_json).context("bundle is not JSON")?;
    let entry = b["verificationMaterial"]["tlogEntries"]
        .get(0)
        .ok_or_else(|| anyhow!("bundle has no transparency-log entry"))?;
    let body = entry["canonicalizedBody"]
        .as_str()
        .and_then(|s| B64.decode(s).ok())
        .ok_or_else(|| anyhow!("bundle entry has no canonicalized body"))?;

    // 1. The entry is about this artifact.
    let digest = hex::encode(Sha256::digest(artifact));
    let body_json: serde_json::Value =
        serde_json::from_slice(&body).context("entry body is not JSON")?;
    let recorded = body_json["spec"]["data"]["hash"]["value"]
        .as_str()
        .unwrap_or("");
    if !recorded.eq_ignore_ascii_case(&digest) {
        bail!("the transparency-log entry is for sha256 {recorded}, not this file ({digest})");
    }

    // 2. Inclusion proof.
    let proof = &entry["inclusionProof"];
    let index = as_u64(&proof["logIndex"]).ok_or_else(|| anyhow!("bundle: no logIndex"))?;
    let size = as_u64(&proof["treeSize"]).ok_or_else(|| anyhow!("bundle: no treeSize"))?;
    let root = b64_32(&proof["rootHash"], "rootHash")?;
    let hashes: Vec<[u8; 32]> = proof["hashes"]
        .as_array()
        .ok_or_else(|| anyhow!("bundle: no inclusion proof hashes"))?
        .iter()
        .map(|h| b64_32(h, "proof hash"))
        .collect::<Result<_>>()?;
    let computed = root_from_inclusion_proof(index, size, leaf_hash(&body), &hashes)?;
    if computed != root {
        bail!("inclusion proof does not lead to the stated root hash");
    }

    // 3. Signed checkpoint for that root.
    let note = proof["checkpoint"]["envelope"]
        .as_str()
        .ok_or_else(|| anyhow!("bundle has no checkpoint"))?;
    let cp = verify_checkpoint(note, trusted)?;
    if cp.root != root || cp.size != size {
        bail!("the signed checkpoint states a different tree than the inclusion proof");
    }
    Ok(InclusionReport {
        log_origin: cp.origin,
        log_index: index,
        tree_size: size,
    })
}

/// Test and fixture helpers: build a log, a proof and a signed checkpoint.
pub mod testing {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// Root of the RFC 6962 tree over `leaves` (leaf hashes).
    pub fn root(leaves: &[[u8; 32]]) -> [u8; 32] {
        match leaves.len() {
            0 => Sha256::digest([]).into(),
            1 => leaves[0],
            n => {
                let k = n.next_power_of_two() / 2;
                let k = if k == n { n / 2 } else { k };
                node_hash(&root(&leaves[..k]), &root(&leaves[k..]))
            }
        }
    }

    /// RFC 6962 audit path for leaf `m`.
    pub fn path(m: usize, leaves: &[[u8; 32]]) -> Vec<[u8; 32]> {
        let n = leaves.len();
        if n <= 1 {
            return Vec::new();
        }
        let k = n.next_power_of_two() / 2;
        let k = if k == n { n / 2 } else { k };
        if m < k {
            let mut p = path(m, &leaves[..k]);
            p.push(root(&leaves[k..]));
            p
        } else {
            let mut p = path(m - k, &leaves[k..]);
            p.push(root(&leaves[..k]));
            p
        }
    }

    /// A C2SP signed note for `origin`, `size`, `root`.
    pub fn checkpoint(origin: &str, size: u64, root: &[u8; 32], key: &SigningKey) -> String {
        let body = format!("{origin}\n{size}\n{}\n", B64.encode(root));
        let sig = key.sign(body.as_bytes());
        let mut raw = note_key_hash(origin, &key.verifying_key()).to_vec();
        raw.extend_from_slice(&sig.to_bytes());
        format!("{body}\n\u{2014} {origin} {}\n", B64.encode(raw))
    }

    /// A Sigstore-shaped bundle recording `artifact` at `index` in a log of
    /// `size` entries signed by `key`.
    pub fn bundle(
        artifact: &[u8],
        index: usize,
        size: usize,
        origin: &str,
        key: &SigningKey,
    ) -> String {
        let body = serde_json::json!({
            "apiVersion": "0.0.1",
            "kind": "hashedrekord",
            "spec": { "data": { "hash": { "algorithm": "sha256", "value": hex::encode(Sha256::digest(artifact)) } } }
        })
        .to_string();
        let mut leaves: Vec<[u8; 32]> = (0..size)
            .map(|i| leaf_hash(format!("other entry {i}").as_bytes()))
            .collect();
        leaves[index] = leaf_hash(body.as_bytes());
        let r = root(&leaves);
        serde_json::json!({
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "verificationMaterial": { "tlogEntries": [ {
                "logIndex": index.to_string(),
                "canonicalizedBody": B64.encode(body.as_bytes()),
                "inclusionProof": {
                    "logIndex": index.to_string(),
                    "treeSize": size.to_string(),
                    "rootHash": B64.encode(r),
                    "hashes": path(index, &leaves).iter().map(|h| B64.encode(h)).collect::<Vec<_>>(),
                    "checkpoint": { "envelope": checkpoint(origin, size as u64, &r, key) }
                }
            } ] }
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use ed25519_dalek::SigningKey;

    fn log() -> (SigningKey, Vec<TrustedLog>) {
        let k = SigningKey::from_bytes(&[7u8; 32]);
        let t = vec![TrustedLog {
            origin: "log.test/v1".into(),
            key: k.verifying_key(),
        }];
        (k, t)
    }

    #[test]
    fn inclusion_proofs_verify_for_every_position_and_size() {
        for size in 1..=17usize {
            let leaves: Vec<[u8; 32]> = (0..size).map(|i| leaf_hash(&[i as u8])).collect();
            let r = root(&leaves);
            for i in 0..size {
                let got =
                    root_from_inclusion_proof(i as u64, size as u64, leaves[i], &path(i, &leaves))
                        .unwrap();
                assert_eq!(got, r, "size {size} index {i}");
                // A wrong index or leaf never reaches the root.
                if size > 1 {
                    let wrong = root_from_inclusion_proof(
                        ((i + 1) % size) as u64,
                        size as u64,
                        leaves[i],
                        &path(i, &leaves),
                    );
                    assert!(wrong.map(|w| w != r).unwrap_or(true));
                }
            }
        }
    }

    #[test]
    fn release_bundle_inclusion_is_checked_offline() {
        let (key, trusted) = log();
        let artifact = b"pledge binary bytes";
        let bundle = super::testing::bundle(artifact, 5, 11, "log.test/v1", &key);
        let r = verify_bundle(&bundle, artifact, &trusted).unwrap();
        assert_eq!((r.log_index, r.tree_size), (5, 11));

        // Another file: its digest is not the entry's.
        let e = verify_bundle(&bundle, b"tampered", &trusted)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not this file"), "{e}");

        // An untrusted log key (a forged log) is refused.
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let forged = super::testing::bundle(artifact, 5, 11, "log.test/v1", &other);
        let e = verify_bundle(&forged, artifact, &trusted)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not signed by a trusted"), "{e}");

        // A proof edited to point at another root is refused.
        let mut v: serde_json::Value = serde_json::from_str(&bundle).unwrap();
        v["verificationMaterial"]["tlogEntries"][0]["inclusionProof"]["hashes"][0] =
            serde_json::json!(B64.encode([0u8; 32]));
        let e = verify_bundle(&v.to_string(), artifact, &trusted)
            .unwrap_err()
            .to_string();
        assert!(e.contains("does not lead to the stated root"), "{e}");

        // No trusted logs at all: refused, never skipped.
        assert!(verify_bundle(&bundle, artifact, &[]).is_err());
    }
}
