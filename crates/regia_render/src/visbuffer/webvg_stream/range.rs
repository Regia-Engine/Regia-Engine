// SPDX-License-Identifier: MPL-2.0
//! HTTP Range request coalescing and RFC 9110 `206 Partial Content` validation for streamed
//! VGPK v1 packs (`docs/specs/147-web-virtual-geometry.md` § 4.2, ADR-15788).
//!
//! Coalescing uses fixed byte constants rather than a wall-clock RTT estimate: neighboring
//! requested pages in file order merge when the gap between them is at most
//! [`WEBVG_RANGE_COALESCE_GAP_BYTES`] (16 384 bytes) and the resulting inclusive byte span is
//! at most [`WEBVG_RANGE_MAX_SPAN_BYTES`] (1 MiB).
//!
//! A `200 OK` whole-pack response to a Range request is rejected with
//! [`WebvgStreamError::RangeDenied`] (`webvg_range_denied`) and is never substituted for the
//! requested slice (`docs/specs/141-web-games.md` § 2.3).

use std::collections::BTreeMap;

use super::WebvgStreamError;
use super::pack::{
    WEBVG_PACK_HEADER_BYTES, WebvgStreamDirectoryEntry, WebvgStreamPackHeader, parse_directory,
    parse_pack_header,
};

/// Maximum byte gap between two neighboring requested payloads that merges into one Range
/// request (spec 147 § 4.2: fixed at 16 384 bytes, never wall-clock adaptive).
pub const WEBVG_RANGE_COALESCE_GAP_BYTES: u64 = 16_384;

/// Maximum inclusive byte span of a coalesced Range request (spec 147 § 4.2: 1 MiB).
pub const WEBVG_RANGE_MAX_SPAN_BYTES: u64 = 1_048_576;

/// Inclusive HTTP byte range `bytes=start-end` (RFC 9110 § 14.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WebvgByteRange {
    /// First byte index (inclusive).
    pub start: u64,
    /// Last byte index (inclusive, always `>= start`).
    pub end_inclusive: u64,
}

impl WebvgByteRange {
    /// Constructs an inclusive byte range `[start, end_inclusive]`.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] if `start > end_inclusive` or if the
    /// inclusive byte length overflows `u64`.
    pub fn new(start: u64, end_inclusive: u64) -> Result<Self, WebvgStreamError> {
        if start > end_inclusive {
            return Err(WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!("invalid byte range {start}-{end_inclusive}: start > end"),
            });
        }
        if (end_inclusive - start).checked_add(1).is_none() {
            return Err(WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!("byte range {start}-{end_inclusive} length overflows u64"),
            });
        }
        Ok(Self { start, end_inclusive })
    }

    /// Constructs an inclusive byte range from a starting `offset` and positive byte `len`.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] when `len == 0` or `offset + len - 1` overflows.
    pub fn from_offset_len(offset: u64, len: u64) -> Result<Self, WebvgStreamError> {
        if len == 0 {
            return Err(WebvgStreamError::RangeDenied {
                status: 0,
                detail: "range length must be non-zero".to_owned(),
            });
        }
        let end_inclusive = offset
            .checked_add(len - 1)
            .ok_or_else(|| WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!("byte range offset {offset} + len {len} overflows u64"),
            })?;
        Ok(Self {
            start: offset,
            end_inclusive,
        })
    }

    /// Inclusive byte count `end_inclusive - start + 1`.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] if `start > end_inclusive` or on overflow.
    pub fn byte_len(&self) -> Result<u64, WebvgStreamError> {
        let diff =
            self.end_inclusive
                .checked_sub(self.start)
                .ok_or_else(|| WebvgStreamError::RangeDenied {
                    status: 0,
                    detail: format!("invalid byte range {}-{}", self.start, self.end_inclusive),
                })?;
        diff.checked_add(1).ok_or_else(|| WebvgStreamError::RangeDenied {
            status: 0,
            detail: "byte range length overflow".to_owned(),
        })
    }

    /// Formats the RFC 9110 `Range` header value (`bytes=start-end`).
    #[must_use]
    pub fn to_http_range_header(&self) -> String {
        format!("bytes={}-{}", self.start, self.end_inclusive)
    }

    /// Parses an RFC 9110 single-span `Range` header value (`bytes=start-end`).
    #[must_use]
    pub fn parse_http_range_header(header: &str) -> Option<Self> {
        let rest = header.trim().strip_prefix("bytes=")?;
        let (start_str, end_str) = rest.split_once('-')?;
        let start = start_str.parse::<u64>().ok()?;
        let end_inclusive = end_str.parse::<u64>().ok()?;
        Self::new(start, end_inclusive).ok()
    }
}

/// Parsed RFC 9110 `Content-Range: bytes start-end/total` header value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgContentRange {
    /// First byte index in the representation (inclusive).
    pub start: u64,
    /// Last byte index in the representation (inclusive).
    pub end_inclusive: u64,
    /// Complete byte length of the representation.
    pub total: u64,
}

impl WebvgContentRange {
    /// Parses `bytes <start>-<end>/<total>` strictly (rejects unknown `*` totals, unsatisfied
    /// `bytes */total` responses, `start > end`, and `end >= total`).
    #[must_use]
    pub fn parse(header: &str) -> Option<Self> {
        let rest = header.trim().strip_prefix("bytes ")?;
        let (span, total_str) = rest.split_once('/')?;
        let (start_str, end_str) = span.split_once('-')?;
        if start_str.is_empty()
            || end_str.is_empty()
            || total_str.is_empty()
            || !start_str.bytes().all(|b| b.is_ascii_digit())
            || !end_str.bytes().all(|b| b.is_ascii_digit())
            || !total_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let start = start_str.parse::<u64>().ok()?;
        let end_inclusive = end_str.parse::<u64>().ok()?;
        let total = total_str.parse::<u64>().ok()?;
        if start > end_inclusive || end_inclusive >= total {
            return None;
        }
        Some(Self {
            start,
            end_inclusive,
            total,
        })
    }

    /// Formats the RFC 9110 `Content-Range` header value.
    #[must_use]
    pub fn to_header_value(&self) -> String {
        format!("bytes {}-{}/{}", self.start, self.end_inclusive, self.total)
    }

    /// Inclusive byte length `end_inclusive - start + 1`.
    #[must_use]
    pub fn byte_len(&self) -> Option<u64> {
        self.end_inclusive.checked_sub(self.start)?.checked_add(1)
    }
}

/// One requested page payload location fed into [`plan_page_ranges`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgRangePageRequest {
    /// Directory page identifier.
    pub page_id: u32,
    /// Absolute byte offset of the `VGPG` payload in the pack file.
    pub file_offset: u64,
    /// Byte length of the `VGPG` payload (including its 32-byte header).
    pub payload_length: u32,
}

impl WebvgRangePageRequest {
    /// Builds a request from a validated [`WebvgStreamDirectoryEntry`].
    #[must_use]
    pub const fn from_directory_entry(entry: &WebvgStreamDirectoryEntry) -> Self {
        Self {
            page_id: entry.page_id,
            file_offset: entry.payload_file_offset,
            payload_length: entry.payload_length,
        }
    }
}

/// Location of one requested page's payload inside a coalesced [`WebvgPlannedRange`] body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgRangePageSlice {
    /// Directory page identifier.
    pub page_id: u32,
    /// Byte offset from the start of the coalesced range response body.
    pub offset_in_range: usize,
    /// Exact payload byte length to slice out of the response body.
    pub length: usize,
    /// Original absolute file offset in the pack.
    pub file_offset: u64,
}

/// One planned HTTP Range fetch covering one or more coalesced pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgPlannedRange {
    /// Inclusive byte range to request via `Range: bytes=start-end`.
    pub range: WebvgByteRange,
    /// Page slices extracted from the 206 response body (intervening pad/unrequested bytes are
    /// ignored).
    pub pages: Vec<WebvgRangePageSlice>,
}

/// Plans coalesced HTTP Range requests for `requests` in ascending file order (spec 147 § 4.2).
///
/// Adjacent requested payloads merge into the same range when the byte gap
/// `next_start - prev_end_exclusive` is at most [`WEBVG_RANGE_COALESCE_GAP_BYTES`] (16 384)
/// and the merged inclusive byte span is at most [`WEBVG_RANGE_MAX_SPAN_BYTES`] (1 048 576).
/// Duplicate `page_id` requests with matching spans are deduplicated.
///
/// # Errors
///
/// Returns [`WebvgStreamError::RangeDenied`] if any request has `payload_length == 0`,
/// overflows `u64`/`usize`, or repeats a `page_id` with conflicting byte coordinates.
pub fn plan_page_ranges(
    requests: &[WebvgRangePageRequest],
) -> Result<Vec<WebvgPlannedRange>, WebvgStreamError> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let mut dedup: BTreeMap<u32, WebvgRangePageRequest> = BTreeMap::new();
    for &req in requests {
        if req.payload_length == 0 {
            return Err(WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!("page {} requested with zero payload_length", req.page_id),
            });
        }
        req.file_offset
            .checked_add(u64::from(req.payload_length))
            .ok_or_else(|| WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!("page {} file range overflows u64", req.page_id),
            })?;
        if let Some(prev) = dedup.insert(req.page_id, req)
            && prev != req
        {
            return Err(WebvgStreamError::RangeDenied {
                status: 0,
                detail: format!(
                    "conflicting duplicate request for page {}: {:?} vs {:?}",
                    req.page_id, prev, req
                ),
            });
        }
    }

    let mut ordered: Vec<WebvgRangePageRequest> = dedup.into_values().collect();
    ordered.sort_by_key(|r| (r.file_offset, r.payload_length, r.page_id));

    let mut planned: Vec<WebvgPlannedRange> = Vec::new();
    let mut current_start = ordered[0].file_offset;
    let mut current_end_excl = ordered[0].file_offset + u64::from(ordered[0].payload_length);
    let mut current_pages = vec![WebvgRangePageSlice {
        page_id: ordered[0].page_id,
        offset_in_range: 0,
        length: ordered[0].payload_length as usize,
        file_offset: ordered[0].file_offset,
    }];

    for req in &ordered[1..] {
        let next_start = req.file_offset;
        let next_end_excl = req.file_offset + u64::from(req.payload_length);
        let gap = next_start.saturating_sub(current_end_excl);
        let merged_end_excl = current_end_excl.max(next_end_excl);
        let merged_span = merged_end_excl - current_start;

        if gap <= WEBVG_RANGE_COALESCE_GAP_BYTES && merged_span <= WEBVG_RANGE_MAX_SPAN_BYTES {
            let offset_in_range =
                usize::try_from(next_start - current_start).map_err(|_| WebvgStreamError::RangeDenied {
                    status: 0,
                    detail: "coalesced page offset exceeds usize".to_owned(),
                })?;
            current_end_excl = merged_end_excl;
            current_pages.push(WebvgRangePageSlice {
                page_id: req.page_id,
                offset_in_range,
                length: req.payload_length as usize,
                file_offset: req.file_offset,
            });
        } else {
            let range = WebvgByteRange::from_offset_len(current_start, current_end_excl - current_start)?;
            planned.push(WebvgPlannedRange {
                range,
                pages: current_pages,
            });
            current_start = next_start;
            current_end_excl = next_end_excl;
            current_pages = vec![WebvgRangePageSlice {
                page_id: req.page_id,
                offset_in_range: 0,
                length: req.payload_length as usize,
                file_offset: req.file_offset,
            }];
        }
    }

    let range = WebvgByteRange::from_offset_len(current_start, current_end_excl - current_start)?;
    planned.push(WebvgPlannedRange {
        range,
        pages: current_pages,
    });
    Ok(planned)
}

/// HTTP response returned by a [`WebvgRangeSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgRangeResponse {
    /// HTTP status code (`206` required for success; `200` is denied).
    pub status: u16,
    /// Value of the `Content-Range` response header, if present.
    pub content_range: Option<String>,
    /// Response body bytes.
    pub body: Vec<u8>,
}

/// Validates an HTTP Range response against `requested` (RFC 9110, spec 147 § 4.2).
///
/// Requires HTTP `206`, a valid `Content-Range: bytes start-end/total` matching `requested`
/// exactly, and `response.body.len() == requested.byte_len()`. Any `200` whole-file response
/// returns [`WebvgStreamError::RangeDenied`].
///
/// # Errors
///
/// Returns [`WebvgStreamError::RangeDenied`] whenever the status, header, or body length
/// fails strict RFC 9110 validation.
pub fn validate_range_response(
    requested: WebvgByteRange,
    response: &WebvgRangeResponse,
) -> Result<WebvgContentRange, WebvgStreamError> {
    let expected_len = requested.byte_len()?;
    if response.status != 206 {
        return Err(WebvgStreamError::RangeDenied {
            status: response.status,
            detail: format!(
                "expected HTTP 206 Partial Content for {}, got HTTP {}",
                requested.to_http_range_header(),
                response.status
            ),
        });
    }
    let header_value = response
        .content_range
        .as_deref()
        .ok_or_else(|| WebvgStreamError::RangeDenied {
            status: response.status,
            detail: "HTTP 206 response missing Content-Range header".to_owned(),
        })?;
    let parsed = WebvgContentRange::parse(header_value).ok_or_else(|| WebvgStreamError::RangeDenied {
        status: response.status,
        detail: format!("malformed Content-Range header `{header_value}`"),
    })?;
    if parsed.start != requested.start || parsed.end_inclusive != requested.end_inclusive {
        return Err(WebvgStreamError::RangeDenied {
            status: response.status,
            detail: format!(
                "Content-Range {}-{} does not match requested {}-{}",
                parsed.start, parsed.end_inclusive, requested.start, requested.end_inclusive
            ),
        });
    }
    let actual_len = response.body.len() as u64;
    if actual_len != expected_len {
        return Err(WebvgStreamError::RangeDenied {
            status: response.status,
            detail: format!(
                "HTTP 206 body length {actual_len} does not match expected inclusive span {expected_len}"
            ),
        });
    }
    Ok(parsed)
}

/// Abstract byte-range transport implemented by in-memory test sources and platform HTTP
/// bindings.
pub trait WebvgRangeSource {
    /// Issues one `Range: bytes=start-end` request and returns the raw HTTP status,
    /// `Content-Range` header, and body.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] if the transport cannot complete the request.
    fn fetch_range(&mut self, range: WebvgByteRange) -> Result<WebvgRangeResponse, WebvgStreamError>;
}

/// Simulated server behavior for [`InMemoryRangeSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InMemoryRangeMode {
    /// Honor RFC 9110 `Range` requests with HTTP `206` and `Content-Range` (or `416` if out of
    /// bounds).
    PartialContent206,
    /// Ignore `Range` and return HTTP `200` with the entire file body (triggers
    /// `webvg_range_denied`).
    WholeFile200,
    /// Return HTTP `206` with the slice but omit the `Content-Range` header.
    MissingContentRange,
    /// Return HTTP `206` and valid `Content-Range` but drop the last byte of the body.
    TruncatedBody,
    /// Return HTTP `206` with a shifted `Content-Range` header that disagrees with the request.
    MismatchedContentRange,
}

/// Socket-free in-memory byte source that simulates RFC 9110 `206` partial responses and `200`
/// whole-file refusals while recording every requested [`WebvgByteRange`].
#[derive(Clone, Debug)]
pub struct InMemoryRangeSource {
    bytes: Vec<u8>,
    mode: InMemoryRangeMode,
    recorded_ranges: Vec<WebvgByteRange>,
}

impl InMemoryRangeSource {
    /// Creates an in-memory range source backed by `bytes` in `mode`.
    #[must_use]
    pub const fn new(bytes: Vec<u8>, mode: InMemoryRangeMode) -> Self {
        Self {
            bytes,
            mode,
            recorded_ranges: Vec::new(),
        }
    }

    /// Creates a source that responds with HTTP `206 Partial Content`.
    #[must_use]
    pub const fn partial_206(bytes: Vec<u8>) -> Self {
        Self::new(bytes, InMemoryRangeMode::PartialContent206)
    }

    /// Creates a source that ignores `Range` and answers HTTP `200 OK` with the entire file.
    #[must_use]
    pub const fn whole_file_200(bytes: Vec<u8>) -> Self {
        Self::new(bytes, InMemoryRangeMode::WholeFile200)
    }

    /// Changes the simulated response mode for subsequent requests.
    pub fn set_mode(&mut self, mode: InMemoryRangeMode) {
        self.mode = mode;
    }

    /// Returns every byte range requested so far in call order.
    #[must_use]
    pub fn recorded_ranges(&self) -> &[WebvgByteRange] {
        &self.recorded_ranges
    }

    /// Returns the formatted `Range` header values seen so far.
    #[must_use]
    pub fn recorded_headers(&self) -> Vec<String> {
        self.recorded_ranges
            .iter()
            .map(WebvgByteRange::to_http_range_header)
            .collect()
    }

    /// Clears the recorded range history.
    pub fn clear_recorded(&mut self) {
        self.recorded_ranges.clear();
    }

    /// Total length in bytes of the backing pack representation.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.bytes.len()
    }
}

impl WebvgRangeSource for InMemoryRangeSource {
    fn fetch_range(&mut self, range: WebvgByteRange) -> Result<WebvgRangeResponse, WebvgStreamError> {
        self.recorded_ranges.push(range);
        let total = self.bytes.len() as u64;
        if self.mode == InMemoryRangeMode::WholeFile200 {
            return Ok(WebvgRangeResponse {
                status: 200,
                content_range: None,
                body: self.bytes.clone(),
            });
        }
        if range.start > range.end_inclusive || range.end_inclusive >= total {
            return Ok(WebvgRangeResponse {
                status: 416,
                content_range: Some(format!("bytes */{total}")),
                body: Vec::new(),
            });
        }
        let start = usize::try_from(range.start).map_err(|_| WebvgStreamError::RangeDenied {
            status: 416,
            detail: "range start exceeds usize".to_owned(),
        })?;
        let end_excl =
            usize::try_from(range.end_inclusive + 1).map_err(|_| WebvgStreamError::RangeDenied {
                status: 416,
                detail: "range end exceeds usize".to_owned(),
            })?;
        let mut body = self.bytes[start..end_excl].to_vec();
        let header = WebvgContentRange {
            start: range.start,
            end_inclusive: range.end_inclusive,
            total,
        }
        .to_header_value();

        match self.mode {
            InMemoryRangeMode::PartialContent206 | InMemoryRangeMode::WholeFile200 => {
                Ok(WebvgRangeResponse {
                    status: 206,
                    content_range: Some(header),
                    body,
                })
            }
            InMemoryRangeMode::MissingContentRange => Ok(WebvgRangeResponse {
                status: 206,
                content_range: None,
                body,
            }),
            InMemoryRangeMode::TruncatedBody => {
                body.pop();
                Ok(WebvgRangeResponse {
                    status: 206,
                    content_range: Some(header),
                    body,
                })
            }
            InMemoryRangeMode::MismatchedContentRange => {
                let shifted_end = if range.end_inclusive > range.start {
                    range.end_inclusive - 1
                } else if range.end_inclusive + 1 < total {
                    range.end_inclusive + 1
                } else {
                    range.end_inclusive
                };
                let shifted_start = if shifted_end == range.end_inclusive && range.start > 0 {
                    range.start - 1
                } else {
                    range.start
                };
                let wrong = WebvgContentRange {
                    start: shifted_start,
                    end_inclusive: shifted_end,
                    total,
                }
                .to_header_value();
                Ok(WebvgRangeResponse {
                    status: 206,
                    content_range: Some(wrong),
                    body,
                })
            }
        }
    }
}

/// Raw `VGPG` page payload bytes extracted from a validated HTTP 206 range response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgFetchedPage {
    /// Directory page identifier.
    pub page_id: u32,
    /// Exact payload bytes sliced from the 206 body (excluding any coalesced pad bytes).
    pub payload: Vec<u8>,
}

/// Pure HTTP Range client for VGPK v1 streaming over any [`WebvgRangeSource`].
#[derive(Debug)]
pub struct WebvgRangeClient<S: WebvgRangeSource> {
    source: S,
}

impl<S: WebvgRangeSource> WebvgRangeClient<S> {
    /// Wraps `source` in a validating Range client.
    #[must_use]
    pub const fn new(source: S) -> Self {
        Self { source }
    }

    /// Borrows the underlying range source.
    #[must_use]
    pub const fn source(&self) -> &S {
        &self.source
    }

    /// Mutably borrows the underlying range source.
    #[must_use]
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Consumes the client and returns the underlying source.
    #[must_use]
    pub fn into_source(self) -> S {
        self.source
    }

    /// Fetches a single inclusive byte range and validates the RFC 9110 `206` response.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] if the source returns `200`, another non-206
    /// status, a missing/mismatched `Content-Range`, or a mismatched body length.
    pub fn fetch_range(
        &mut self,
        range: WebvgByteRange,
    ) -> Result<(Vec<u8>, WebvgContentRange), WebvgStreamError> {
        let response = self.source.fetch_range(range)?;
        let content_range = validate_range_response(range, &response)?;
        Ok((response.body, content_range))
    }

    /// Fetches the 128-byte VGPK v1 header and packed directory via HTTP 206 Range requests,
    /// returning `(header, directory, total_file_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] on range refusal or
    /// [`WebvgStreamError::PackUnsupportedVersion`] / [`WebvgStreamError::PackNewerVersion`]
    /// if the header or directory fails v1 validation.
    pub fn fetch_pack_index(
        &mut self,
    ) -> Result<(WebvgStreamPackHeader, Vec<WebvgStreamDirectoryEntry>, u64), WebvgStreamError> {
        let header_range = WebvgByteRange::from_offset_len(0, WEBVG_PACK_HEADER_BYTES as u64)?;
        let (header_bytes, header_cr) = self.fetch_range(header_range)?;
        let header = parse_pack_header(&header_bytes)?;
        let dir_range = header.directory_byte_range()?;
        let (dir_bytes, dir_cr) = self.fetch_range(dir_range)?;
        if dir_cr.total != header_cr.total {
            return Err(WebvgStreamError::RangeDenied {
                status: 206,
                detail: format!(
                    "representation length changed between header ({}) and directory ({})",
                    header_cr.total, dir_cr.total
                ),
            });
        }
        let entries = parse_directory(&header, &dir_bytes, Some(dir_cr.total))?;
        Ok((header, entries, dir_cr.total))
    }

    /// Executes `planned` range fetches and extracts every page's exact payload slice, ignoring
    /// any intervening pad or unrequested bytes inside merged spans.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] on any non-206 response or invalid slice bounds.
    pub fn fetch_planned_ranges(
        &mut self,
        planned: &[WebvgPlannedRange],
    ) -> Result<Vec<WebvgFetchedPage>, WebvgStreamError> {
        let _span = tracing::trace_span!("webvg_range_fetch", ranges = planned.len()).entered();
        let mut out = Vec::new();
        for plan in planned {
            let (body, _content_range) = self.fetch_range(plan.range)?;
            for slice in &plan.pages {
                let end = slice.offset_in_range.checked_add(slice.length).ok_or_else(|| {
                    WebvgStreamError::RangeDenied {
                        status: 206,
                        detail: format!("page {} slice overflows usize", slice.page_id),
                    }
                })?;
                let payload = body
                    .get(slice.offset_in_range..end)
                    .ok_or_else(|| WebvgStreamError::RangeDenied {
                        status: 206,
                        detail: format!(
                            "page {} slice {}..{} out of range for {}-byte body",
                            slice.page_id,
                            slice.offset_in_range,
                            end,
                            body.len()
                        ),
                    })?
                    .to_vec();
                out.push(WebvgFetchedPage {
                    page_id: slice.page_id,
                    payload,
                });
            }
        }
        Ok(out)
    }

    /// Plans coalesced ranges for `entries` and fetches their `VGPG` payloads via HTTP 206.
    ///
    /// # Errors
    ///
    /// Propagates planning or range-validation errors.
    pub fn fetch_pages(
        &mut self,
        entries: &[WebvgStreamDirectoryEntry],
    ) -> Result<Vec<WebvgFetchedPage>, WebvgStreamError> {
        let requests: Vec<WebvgRangePageRequest> = entries
            .iter()
            .map(WebvgRangePageRequest::from_directory_entry)
            .collect();
        let planned = plan_page_ranges(&requests)?;
        self.fetch_planned_ranges(&planned)
    }
}
