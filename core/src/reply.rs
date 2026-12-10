//! What the image sources (`thumb://`, `tiles://`) answer with, kept free of
//! any HTTP or UI type. A UI shell turns a `Reply` into a protocol response;
//! another UI can take the bytes directly.

/// How long a client may keep an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cache {
    /// Content-addressed: never changes (a year, immutable).
    Immutable,
    /// Keep for this many seconds.
    MaxAge(u64),
    /// May be kept but must be revalidated before reuse.
    NoCache,
    /// Must not be kept at all.
    NoStore,
}

impl Cache {
    /// The `Cache-Control` value for this policy.
    pub fn header_value(self) -> String {
        match self {
            Cache::Immutable => "public, max-age=31536000, immutable".to_owned(),
            Cache::MaxAge(secs) => format!("public, max-age={secs}"),
            Cache::NoCache => "no-cache".to_owned(),
            Cache::NoStore => "no-store".to_owned(),
        }
    }
}

/// An image source's answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Image { bytes: Vec<u8>, content_type: &'static str, cache: Cache },
    /// No image. `status` uses HTTP codes (400, 404, 503) since that is
    /// what the one current consumer needs; `reason` is for logs and
    /// error bodies.
    Missing { status: u16, reason: &'static str },
}

impl Reply {
    pub fn jpeg(bytes: Vec<u8>, cache: Cache) -> Reply {
        Reply::Image { bytes, content_type: "image/jpeg", cache }
    }

    pub fn png(bytes: Vec<u8>, cache: Cache) -> Reply {
        Reply::Image { bytes, content_type: "image/png", cache }
    }

    pub fn missing(status: u16, reason: &'static str) -> Reply {
        Reply::Missing { status, reason }
    }
}
