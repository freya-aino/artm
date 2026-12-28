//! What a vendor actually serves, asked over the wire.
//!
//! [`crate::vendor`] holds endpoints and refuses to hold model ids, because a
//! compiled-in catalogue is stale within a month and stale **silently**. This
//! module is the other half of that decision: the ids are not written down,
//! they are asked for, from the endpoint that would be serving them. A list
//! produced this way cannot be out of date, because there is nothing to be out
//! of date — and when the endpoint will not say, the answer is "this vendor did
//! not say" rather than a guess.
//!
//! Three decisions:
//!
//! - **One request shape for both wires.** Anthropic's `GET /v1/models` and the
//!   OpenAI shape's `GET /v1/models` differ in the auth header and in nothing
//!   else that matters here: both answer `{"data":[{"id":…}]}`, which is the
//!   only field this module reads. So [`parse`] is one function over both, and
//!   a vendor speaking either wire is listed by the same code.
//! - **Not listing is a verdict, not an error.** A gateway is entitled to
//!   implement `/chat/completions` and not `/models`; a vendor whose key is not
//!   in this shell cannot be asked at all. Both are [`Listing`] variants with
//!   something to say, for the same reason [`crate::probe::ProbeOutcome`] has
//!   five variants rather than a boolean: the failures send the user to
//!   different places, and "no models" on a line by itself sends them nowhere.
//! - **A listing is never a validation.** An id appearing here means the vendor
//!   published it, not that this organisation may call it or that artm has a
//!   price for it. The interface says "from the vendor" and the model a user
//!   runs is still whatever they type.
//!
//! Nothing here retries. A listing is a question about now, asked while
//! somebody waits — the same argument [`crate::probe`] makes for its single
//! attempt.

use std::time::Duration;

use serde_json::Value;

use crate::anthropic::{API_VERSION, Credential};
use crate::vendor::Wire;

/// How long one vendor has to answer before it is reported as unreachable.
///
/// Ten seconds, and the figure is a reading of what this is for rather than of
/// a network: `/model list` asks every configured vendor at once and a person
/// is watching, so the whole command is as slow as its slowest endpoint. A
/// vendor that has not answered in ten seconds has told you what you needed to
/// know about listing its catalogue interactively.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(10);

/// What came back when a vendor was asked what it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// The ids the endpoint published, in the order it published them.
    Listed(Vec<String>),
    /// The vendor wants a key and this process has none, so nothing was sent.
    /// **No request was made**, which is why this is not `Unauthorized`.
    NoCredential { wanted: Option<String> },
    /// The endpoint answered, and does not implement a models endpoint. The
    /// credential was not checked.
    Unsupported { status: u16 },
    /// The credential was rejected.
    Unauthorized { status: u16, detail: String },
    /// No answer, or an answer nothing could be read from.
    Unreachable { detail: String },
}

impl Listing {
    /// The ids, when there are any.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        match self {
            Self::Listed(ids) => ids,
            _ => &[],
        }
    }

    /// One short phrase for the line this vendor gets when it listed nothing.
    ///
    /// Written to sit after the vendor's name on one row, so each one names
    /// what to do about it and none of them is the word "error".
    #[must_use]
    pub fn why(&self) -> String {
        match self {
            Self::Listed(ids) if ids.is_empty() => {
                "the endpoint answered with an empty list".to_owned()
            }
            Self::Listed(ids) => format!("{} model(s)", ids.len()),
            Self::NoCredential { wanted: Some(var) } => {
                format!("no key in this shell - export {var}, or `/key` accepts one")
            }
            Self::NoCredential { wanted: None } => {
                "no key for it - `/key` accepts one, `/key save` writes it down".to_owned()
            }
            Self::Unsupported { status } => {
                format!("{status}: this endpoint has no model list, so its ids are its own")
            }
            Self::Unauthorized { status, detail } => format!("{status}: {detail}"),
            Self::Unreachable { detail } => detail.clone(),
        }
    }
}

/// One vendor's answer, with the vendor it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorModels {
    /// The vendor's id, as `/vendor` takes it.
    pub vendor: String,
    /// Its label, for the heading.
    pub label: String,
    /// The endpoint that was asked, which is the thing a user debugging a 404
    /// needs to see.
    pub endpoint: String,
    pub listing: Listing,
}

/// Read a models response into ids.
///
/// A pure function of the status and the body, which is what lets every branch
/// be tested without a network — the same seam [`crate::probe::classify`] is
/// drawn at, and for the same reason.
#[must_use]
pub fn parse(status: u16, body: &str) -> Listing {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if status == 200 {
        let Some(data) = parsed.as_ref().and_then(|v| v.get("data")).and_then(Value::as_array)
        else {
            // A 200 with no `data` array is a proxy with an opinion, a captive
            // portal, or a path that answers everything. Reporting it as an
            // empty catalogue would be a claim about the vendor that nothing
            // here is in a position to make.
            return Listing::Unreachable {
                detail: format!(
                    "the endpoint answered 200 with no model list in it: {}",
                    short(body)
                ),
            };
        };
        let ids: Vec<String> = data
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect();
        return Listing::Listed(ids);
    }

    let error = parsed.as_ref().and_then(|v| v.get("error"));
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| short(body), ToString::to_string);
    match status {
        401 | 403 => Listing::Unauthorized { status, detail: message },
        404 | 405 | 501 => Listing::Unsupported { status },
        _ => Listing::Unreachable { detail: format!("{status}: {message}") },
    }
}

/// Keep an unreadable body short enough for one line.
fn short(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "no response body".to_owned();
    }
    if trimmed.chars().count() <= 200 {
        return trimmed.to_owned();
    }
    trimmed.chars().take(200).collect::<String>() + "…"
}

/// The URL a vendor's model list is at.
///
/// The Anthropic wire's base URL is the API root and its paths carry the `/v1`;
/// the OpenAI shape's base URL already ends in the version segment, which is
/// why every entry in the catalogue that speaks it has `/v1` in its
/// `base_url`. That asymmetry is the one in [`crate::anthropic`] and
/// [`crate::openai`] already — it is restated here rather than worked around,
/// because a `/models` path invented from the other convention is a 404 that
/// looks like a vendor without a catalogue.
#[must_use]
pub fn url_for(base_url: &str, wire: Wire) -> String {
    let base = base_url.trim_end_matches('/');
    match wire {
        Wire::Anthropic => format!("{base}/v1/models"),
        Wire::OpenAi => format!("{base}/models"),
    }
}

/// Ask one endpoint what it serves.
///
/// Never an `Err`: every way this can go wrong is something the user needs to
/// read on the vendor's own line, and a command that lists nine vendors must
/// not fail because the tenth is down.
pub async fn list(
    http: &reqwest::Client,
    base_url: &str,
    wire: Wire,
    credential: Option<&Credential>,
) -> Listing {
    match tokio::time::timeout(LIST_TIMEOUT, list_once(http, base_url, wire, credential)).await {
        Ok(listing) => listing,
        Err(_) => {
            Listing::Unreachable { detail: format!("no answer in {}s", LIST_TIMEOUT.as_secs()) }
        }
    }
}

async fn list_once(
    http: &reqwest::Client,
    base_url: &str,
    wire: Wire,
    credential: Option<&Credential>,
) -> Listing {
    let mut req = http.get(url_for(base_url, wire));
    if wire == Wire::Anthropic {
        req = req.header("anthropic-version", API_VERSION);
    }
    req = match (wire, credential) {
        (_, None) => req,
        // The Anthropic wire's own header, and a bearer token everywhere else.
        // Sending a bearer token to Anthropic authenticates nothing and sending
        // `x-api-key` to a gateway is a header it ignores, so this is the one
        // place the two wires differ in this module.
        (Wire::Anthropic, Some(Credential::ApiKey(k))) => req.header("x-api-key", k.as_str()),
        (Wire::Anthropic, Some(Credential::OAuthToken(t))) => {
            req.header("authorization", format!("Bearer {}", t.as_str()))
        }
        (Wire::OpenAi, Some(Credential::ApiKey(k))) => {
            req.header("authorization", format!("Bearer {}", k.as_str()))
        }
        (Wire::OpenAi, Some(Credential::OAuthToken(t))) => {
            req.header("authorization", format!("Bearer {}", t.as_str()))
        }
    };
    let mut response = match req.send().await {
        Ok(r) => r,
        Err(e) => return Listing::Unreachable { detail: e.to_string() },
    };
    let status = response.status().as_u16();
    // Bounded in size as `LIST_TIMEOUT` bounds it in time: an endpoint is
    // somebody else's, and ten seconds of a fast one is a lot of memory. And a
    // body that breaks off is the error it is, not an empty list -- which is
    // what `text().unwrap_or_default()` made of it.
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > LIST_BODY_CAP {
                    return Listing::Unreachable {
                        detail: format!(
                            "the answer is larger than {} MiB, so artm stopped reading it",
                            LIST_BODY_CAP >> 20
                        ),
                    };
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return Listing::Unreachable { detail: format!("the answer broke off: {e}") };
            }
        }
    }
    parse(status, &String::from_utf8_lossy(&body))
}

/// The most of a model list artm will read. The largest real catalogue is a
/// few hundred ids, which is tens of kilobytes; this is two orders of
/// magnitude past that.
const LIST_BODY_CAP: usize = 4 << 20;

/// An HTTP client for listing, built the way every other one in this crate is.
pub fn client() -> artm_core::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .user_agent(concat!("artm/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| artm_core::Error::Config(format!("could not build an HTTP client: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One HTTP answer on a loopback port, written raw: a header, then `body`.
    /// Returns the base URL to list from.
    fn serve_once(header: String, body: Vec<u8>) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().expect("an address");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(header.as_bytes());
                // Errors once the client stops reading, which is the point.
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{addr}")
    }

    fn list_from(base_url: &str) -> Listing {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(async {
                let http = client().expect("a client");
                list(&http, base_url, Wire::OpenAi, None).await
            })
    }

    /// Bounded in size, not only in time: an endpoint that answers with more
    /// than any catalogue is is stopped, and said to have been.
    #[test]
    fn an_answer_past_the_cap_is_not_read_whole() {
        let len = LIST_BODY_CAP + (1 << 20);
        let url = serve_once(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"),
            vec![b' '; len],
        );
        let listing = list_from(&url);
        assert!(
            matches!(&listing, Listing::Unreachable { detail } if detail.contains("larger than")),
            "{listing:?}"
        );
    }

    /// A body that breaks off is reported as broken, not as an empty list.
    #[test]
    fn an_answer_that_breaks_off_is_an_error_and_not_an_empty_list() {
        let url = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n".to_owned(),
            b"{\"data\": [".to_vec(),
        );
        let listing = list_from(&url);
        assert!(
            matches!(&listing, Listing::Unreachable { detail } if detail.contains("broke off")),
            "{listing:?}"
        );
    }

    /// Both wires answer in the shape this reads, which is the whole reason
    /// there is one parser.
    #[test]
    fn the_ids_are_read_out_of_either_vendors_answer() {
        let openai = r#"{"object":"list","data":[{"id":"gpt-5","object":"model"},
            {"id":"gpt-5-mini","object":"model"}]}"#;
        assert_eq!(
            parse(200, openai),
            Listing::Listed(vec!["gpt-5".to_owned(), "gpt-5-mini".to_owned()])
        );

        let anthropic = r#"{"data":[{"type":"model","id":"claude-opus-5-5",
            "display_name":"Claude Opus 5.5"}],"has_more":false}"#;
        assert_eq!(parse(200, anthropic), Listing::Listed(vec!["claude-opus-5-5".to_owned()]));
    }

    /// A 200 that carried no list is not an empty catalogue. A proxy answering
    /// every path with a page returns one, and calling that "this vendor serves
    /// nothing" is the one answer this must never give.
    #[test]
    fn a_two_hundred_with_no_list_in_it_is_unreachable_and_not_an_empty_catalogue() {
        match parse(200, "<html>hello</html>") {
            Listing::Unreachable { detail } => {
                assert!(detail.contains("no model list"), "{detail}")
            }
            other => panic!("{other:?}"),
        }
        // And an endpoint that really does serve nothing says so in the shape,
        // which is a different answer.
        assert_eq!(parse(200, r#"{"data":[]}"#), Listing::Listed(Vec::new()));
        assert_eq!(parse(200, r#"{"data":[]}"#).why(), "the endpoint answered with an empty list");
    }

    /// The three failures that send a user to three different places.
    #[test]
    fn each_failure_is_its_own_verdict_with_its_own_sentence() {
        let unauthorized = parse(401, r#"{"error":{"message":"invalid x-api-key"}}"#);
        assert_eq!(
            unauthorized,
            Listing::Unauthorized { status: 401, detail: "invalid x-api-key".to_owned() }
        );

        // A gateway that implements the turn and not the catalogue. Reporting
        // this as a bad key would send somebody to rotate one that was fine.
        assert_eq!(parse(404, "not found"), Listing::Unsupported { status: 404 });
        assert_eq!(parse(405, ""), Listing::Unsupported { status: 405 });
        assert!(parse(404, "").why().contains("no model list"));

        match parse(500, r#"{"error":{"message":"upstream is on fire"}}"#) {
            Listing::Unreachable { detail } => assert!(detail.contains("upstream"), "{detail}"),
            other => panic!("{other:?}"),
        }
    }

    /// A vendor with no key is not asked, and the line says which variable
    /// would have answered the question.
    #[test]
    fn a_vendor_with_no_key_is_told_apart_from_one_that_refused_the_key() {
        let none = Listing::NoCredential { wanted: Some("LUMO_API_KEY".to_owned()) };
        assert!(none.why().contains("LUMO_API_KEY"), "{}", none.why());
        assert!(none.ids().is_empty());
        let unnamed = Listing::NoCredential { wanted: None };
        assert!(unnamed.why().contains("/key"), "{}", unnamed.why());
    }

    /// The two path conventions this tree already has, restated rather than
    /// worked around. Getting this wrong is a 404 that looks like a vendor
    /// without a catalogue.
    #[test]
    fn each_wire_keeps_its_own_path_convention() {
        assert_eq!(
            url_for("https://api.anthropic.com", Wire::Anthropic),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            url_for("https://api.openai.com/v1", Wire::OpenAi),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            url_for("http://localhost:11434/v1/", Wire::OpenAi),
            "http://localhost:11434/v1/models",
            "a trailing slash does not become a doubled path"
        );
    }

    /// An id the vendor published is an id, not a promise. A long list is
    /// carried whole rather than truncated here, because what fits on a screen
    /// is the interface's question and not this module's.
    #[test]
    fn every_published_id_is_carried_and_one_without_an_id_is_skipped() {
        let body = r#"{"data":[{"id":"a"},{"object":"model"},{"id":"b"}]}"#;
        assert_eq!(parse(200, body).ids(), ["a".to_owned(), "b".to_owned()]);
        assert_eq!(parse(200, body).why(), "2 model(s)");
    }
}
