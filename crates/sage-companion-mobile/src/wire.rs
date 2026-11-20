use std::fmt::Write;

use sage_companion::{ContentKind, TransferId, TransferOffer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Pair {
        request: Uuid,
        #[serde(deserialize_with = "read_secret")]
        invitation: Zeroizing<String>,
    },
    KnownPeers {
        request: Uuid,
    },
    Reconnect {
        request: Uuid,
        peer: String,
        ipv4: String,
        port: u16,
    },
    Confirm {
        request: Uuid,
        review: Uuid,
        approved: bool,
    },
    PrepareFile {
        session: Uuid,
        request: Uuid,
        name: String,
    },
    PrepareLink {
        session: Uuid,
        request: Uuid,
        link: String,
    },
    Send {
        session: Uuid,
        id: Uuid,
        digest: String,
    },
    Receive {
        session: Uuid,
        id: Uuid,
        digest: String,
        approved: bool,
    },
    Cancel {
        session: Uuid,
        id: Uuid,
    },
    Inbox {
        request: Uuid,
        after: Option<Uuid>,
        revision: Option<String>,
    },
    ReadLink {
        request: Uuid,
        id: Uuid,
        digest: String,
    },
    StageExport {
        request: Uuid,
        id: Uuid,
        digest: String,
    },
    ReleaseExport {
        request: Uuid,
    },
}

#[derive(Serialize)]
pub(crate) struct KnownPeer {
    pub fingerprint: String,
    pub service_name: String,
}

#[derive(Serialize)]
pub(crate) struct Offer {
    id: Uuid,
    kind: &'static str,
    name: String,
    source: String,
    bytes: u64,
    sha256: String,
    digest: String,
    expires: u64,
}

impl From<&TransferOffer> for Offer {
    fn from(value: &TransferOffer) -> Self {
        Self {
            id: uuid(value.id()),
            kind: match value.kind() {
                ContentKind::File => "file",
                ContentKind::HttpsLink => "https_link",
            },
            name: value.display_name().to_owned(),
            source: hex(value.source_peer().as_bytes()),
            bytes: value.size_bytes(),
            sha256: hex(value.content_digest()),
            digest: hex(&value.review_digest()),
            expires: value.expires_at_unix_seconds(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ConnectionEvent {
    pub session: Uuid,
    pub peer: String,
    #[serde(flatten)]
    pub update: Update,
}

#[derive(Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum Update {
    Ready {
        accepts_files: bool,
        accepts_links: bool,
        maximum_file_bytes: u64,
    },
    Prepared {
        request: Uuid,
        offer: Offer,
    },
    IncomingReview {
        offer: Offer,
    },
    IncomingAccepted {
        id: Uuid,
    },
    Offered {
        id: Uuid,
    },
    Progress {
        id: Uuid,
        incoming: bool,
        bytes: u64,
        total: u64,
    },
    Delivered {
        id: Uuid,
        bytes: u64,
        sha256: String,
    },
    Received {
        offer: Offer,
    },
    Rejected {
        id: Uuid,
        detail: String,
    },
    CommandFailed {
        id: Uuid,
        detail: String,
    },
    Closing,
    Closed {
        detail: String,
        uncertain: Vec<Uuid>,
        cleanup_verified: bool,
    },
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event {
    PairReview {
        request: Uuid,
        review: Uuid,
        fingerprint: String,
        local_fingerprint: String,
        code: Option<String>,
    },
    PairFailed {
        request: Uuid,
        detail: String,
    },
    Paired {
        request: Uuid,
        session: Uuid,
        peer: String,
    },
    KnownPeers {
        request: Uuid,
        service_type: &'static str,
        peers: Vec<KnownPeer>,
    },
    Reconnected {
        request: Uuid,
        session: Uuid,
        peer: String,
    },
    Connection(ConnectionEvent),
    Failure {
        request: Uuid,
        detail: String,
    },
    Inbox {
        request: Uuid,
        revision: String,
        after: Option<Uuid>,
        next: Option<Uuid>,
        items: Vec<Offer>,
        total: usize,
    },
    Link {
        request: Uuid,
        id: Uuid,
        digest: String,
        #[serde(serialize_with = "write_secret")]
        link: Zeroizing<String>,
    },
    Export {
        request: Uuid,
        id: Uuid,
        digest: String,
        path: String,
    },
}

fn read_secret<'de, D: Deserializer<'de>>(
    reader: D,
) -> std::result::Result<Zeroizing<String>, D::Error> {
    String::deserialize(reader).map(Zeroizing::new)
}

fn write_secret<S: Serializer>(value: &str, writer: S) -> std::result::Result<S::Ok, S::Error> {
    writer.serialize_str(value)
}

pub(crate) fn uuid(id: TransferId) -> Uuid {
    Uuid::from_bytes(*id.as_bytes())
}

pub(crate) fn transfer_id(id: Uuid) -> crate::Result<TransferId> {
    Ok(TransferId::from_bytes(*id.as_bytes())?)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}").expect("formatting a string cannot fail");
    }
    encoded
}

pub(crate) fn digest(value: &str) -> crate::Result<[u8; 32]> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(crate::Error::InvalidReview);
    }
    let mut out = [0; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| crate::Error::InvalidReview)?;
    }
    Ok(out)
}
