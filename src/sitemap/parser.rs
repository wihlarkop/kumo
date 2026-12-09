use quick_xml::{
    XmlVersion,
    escape::resolve_xml_entity,
    events::{BytesDecl, BytesRef, BytesStart, Event, attributes::Attributes},
    name::{Namespace, ResolveResult},
    reader::NsReader,
};

use super::{SitemapEntry, SitemapSpider};

const SITEMAP_NS_HTTP: &[u8] = b"http://www.sitemaps.org/schemas/sitemap/0.9";
const SITEMAP_NS_HTTPS: &[u8] = b"https://www.sitemaps.org/schemas/sitemap/0.9";
const SITEMAP_NS_GOOGLE_084: &[u8] = b"http://www.google.com/schemas/sitemap/0.84";

#[derive(Debug, Clone)]
pub(super) enum SitemapDocument {
    Urlset(Vec<SitemapEntry>),
    SitemapIndex(Vec<String>),
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Urlset,
    SitemapIndex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    UrlLoc,
    UrlLastmod,
    UrlChangefreq,
    UrlPriority,
    SitemapLoc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Root,
    UrlEntry,
    SitemapEntry,
    Field(FieldKind),
    IgnoredSubtree,
}

enum ResolvedRef {
    Char(char),
    Str(&'static str),
}

#[derive(Default)]
struct UrlEntryBuilder {
    loc: Option<String>,
    lastmod: Option<String>,
    changefreq: Option<String>,
    priority: Option<f32>,
}

impl UrlEntryBuilder {
    fn into_entry(self) -> Option<SitemapEntry> {
        Some(SitemapEntry {
            loc: self.loc?,
            lastmod: self.lastmod,
            changefreq: self.changefreq,
            priority: self.priority,
        })
    }
}

struct SitemapParserState {
    root_kind: Option<RootKind>,
    root_ns: Option<Vec<u8>>,
    root_closed: bool,
    saw_prolog_token: bool,
    xml_version: XmlVersion,
    stack: Vec<Frame>,
    url_entries: Vec<SitemapEntry>,
    sitemap_locs: Vec<String>,
    current_url: Option<UrlEntryBuilder>,
    current_sitemap_loc: Option<String>,
    field_text: String,
    field_corrupted: bool,
}

impl SitemapParserState {
    fn new() -> Self {
        Self {
            root_kind: None,
            root_ns: None,
            root_closed: false,
            saw_prolog_token: false,
            xml_version: XmlVersion::Implicit1_0,
            stack: Vec::with_capacity(4),
            url_entries: Vec::new(),
            sitemap_locs: Vec::new(),
            current_url: None,
            current_sitemap_loc: None,
            field_text: String::new(),
            field_corrupted: false,
        }
    }

    fn begin_field(&mut self, kind: FieldKind) -> Frame {
        self.field_text.clear();
        self.field_corrupted = false;
        Frame::Field(kind)
    }

    fn handle_start(&mut self, e: &BytesStart<'_>, ns: &ResolveResult<'_>) -> bool {
        self.saw_prolog_token = true;
        if !validate_element(e, self.xml_version) {
            return false;
        }

        if self.stack.is_empty() {
            if self.root_closed {
                return false;
            }
            let Some((kind, ns_bytes)) = resolve_root_element(e, ns) else {
                return false;
            };
            self.root_kind = Some(kind);
            self.root_ns = ns_bytes;
            self.stack.push(Frame::Root);
            return true;
        }

        let Ok(matches_ns) = check_child_ns(ns, self.root_ns.as_deref()) else {
            return false;
        };

        let frame = match (
            self.stack.last().copied(),
            self.root_kind,
            matches_ns,
            e.local_name().as_ref(),
        ) {
            (Some(Frame::Root), Some(RootKind::Urlset), true, b"url") => {
                self.current_url = Some(UrlEntryBuilder::default());
                Frame::UrlEntry
            }
            (Some(Frame::Root), Some(RootKind::SitemapIndex), true, b"sitemap") => {
                self.current_sitemap_loc = None;
                Frame::SitemapEntry
            }
            (Some(Frame::UrlEntry), _, true, b"loc") => self.begin_field(FieldKind::UrlLoc),
            (Some(Frame::UrlEntry), _, true, b"lastmod") => self.begin_field(FieldKind::UrlLastmod),
            (Some(Frame::UrlEntry), _, true, b"changefreq") => {
                self.begin_field(FieldKind::UrlChangefreq)
            }
            (Some(Frame::UrlEntry), _, true, b"priority") => {
                self.begin_field(FieldKind::UrlPriority)
            }
            (Some(Frame::SitemapEntry), _, true, b"loc") => self.begin_field(FieldKind::SitemapLoc),
            (Some(Frame::Field(_)), _, _, _) => {
                self.field_corrupted = true;
                Frame::IgnoredSubtree
            }
            _ => Frame::IgnoredSubtree,
        };

        self.stack.push(frame);
        true
    }

    fn handle_empty(&mut self, e: &BytesStart<'_>, ns: &ResolveResult<'_>) -> bool {
        self.saw_prolog_token = true;
        if !validate_element(e, self.xml_version) {
            return false;
        }

        if self.stack.is_empty() {
            if self.root_closed {
                return false;
            }
            let Some((kind, ns_bytes)) = resolve_root_element(e, ns) else {
                return false;
            };
            self.root_kind = Some(kind);
            self.root_ns = ns_bytes;
            self.root_closed = true;
            return true;
        }

        if check_child_ns(ns, self.root_ns.as_deref()).is_err() {
            return false;
        }
        if matches!(self.stack.last(), Some(Frame::Field(_))) {
            self.field_corrupted = true;
        }
        true
    }

    fn handle_end(&mut self) -> bool {
        let Some(frame) = self.stack.pop() else {
            return false;
        };
        match frame {
            Frame::Root => {
                self.root_closed = true;
            }
            Frame::UrlEntry => {
                if let Some(entry) = self
                    .current_url
                    .take()
                    .and_then(UrlEntryBuilder::into_entry)
                {
                    self.url_entries.push(entry);
                }
            }
            Frame::SitemapEntry => {
                if let Some(loc) = self.current_sitemap_loc.take() {
                    self.sitemap_locs.push(loc);
                }
            }
            Frame::Field(kind) => {
                if !self.field_corrupted {
                    apply_field_value(
                        kind,
                        self.field_text.trim(),
                        self.current_url.as_mut(),
                        &mut self.current_sitemap_loc,
                    );
                }
                self.field_text.clear();
                self.field_corrupted = false;
            }
            Frame::IgnoredSubtree => {}
        }
        true
    }

    fn handle_text(&mut self, text: &str) -> bool {
        self.saw_prolog_token = true;
        if !text.chars().all(is_valid_xml_char) {
            return false;
        }
        if self.stack.is_empty() {
            return is_xml_whitespace(text);
        }
        if matches!(self.stack.last(), Some(Frame::Field(_))) && !self.field_corrupted {
            self.field_text.push_str(text);
        }
        true
    }

    fn handle_cdata(&mut self, text: &str) -> bool {
        self.saw_prolog_token = true;
        if self.stack.is_empty() || !text.chars().all(is_valid_xml_char) {
            return false;
        }
        if matches!(self.stack.last(), Some(Frame::Field(_))) && !self.field_corrupted {
            self.field_text.push_str(text);
        }
        true
    }

    fn handle_general_ref(&mut self, reference: &BytesRef<'_>) -> bool {
        self.saw_prolog_token = true;
        if self.stack.is_empty() {
            return false;
        }
        let Some(resolved) = resolve_general_ref(reference) else {
            return false;
        };
        if matches!(self.stack.last(), Some(Frame::Field(_))) && !self.field_corrupted {
            match resolved {
                ResolvedRef::Char(ch) => self.field_text.push(ch),
                ResolvedRef::Str(s) => self.field_text.push_str(s),
            }
        }
        true
    }

    fn finish(self) -> SitemapDocument {
        if !self.stack.is_empty() || !self.root_closed {
            return SitemapDocument::Invalid;
        }
        match self.root_kind {
            Some(RootKind::Urlset) => SitemapDocument::Urlset(self.url_entries),
            Some(RootKind::SitemapIndex) => SitemapDocument::SitemapIndex(self.sitemap_locs),
            None => SitemapDocument::Invalid,
        }
    }
}

fn parse_sitemap_document(body: &str) -> SitemapDocument {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().enable_all_checks(true);
    let mut state = SitemapParserState::new();

    loop {
        let Ok((ns, event)) = reader.read_resolved_event() else {
            return SitemapDocument::Invalid;
        };

        match event {
            Event::Decl(ref decl) => {
                if state.saw_prolog_token || state.root_kind.is_some() {
                    return SitemapDocument::Invalid;
                }
                let Some(version) = validate_xml_decl(decl) else {
                    return SitemapDocument::Invalid;
                };
                state.xml_version = version;
                state.saw_prolog_token = true;
            }
            Event::DocType(_) => {
                // Reject DTDs and entity declarations safely without external resolution.
                return SitemapDocument::Invalid;
            }
            Event::Comment(ref comment) => {
                state.saw_prolog_token = true;
                let Ok(text) = comment.decode() else {
                    return SitemapDocument::Invalid;
                };
                if !text.chars().all(is_valid_xml_char) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::PI(ref pi) => {
                state.saw_prolog_token = true;
                if !validate_pi(pi.target(), pi.as_ref()) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::Start(ref e) => {
                if !state.handle_start(e, &ns) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::Empty(ref e) => {
                if !state.handle_empty(e, &ns) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::End(_) => {
                if !state.handle_end() {
                    return SitemapDocument::Invalid;
                }
            }
            Event::Text(ref e) => {
                let Ok(text) = e.xml10_content() else {
                    return SitemapDocument::Invalid;
                };
                if !state.handle_text(&text) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::CData(ref e) => {
                let Ok(text) = e.xml10_content() else {
                    return SitemapDocument::Invalid;
                };
                if !state.handle_cdata(&text) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::GeneralRef(ref e) => {
                if !state.handle_general_ref(e) {
                    return SitemapDocument::Invalid;
                }
            }
            Event::Eof => return state.finish(),
        }
    }
}

fn validate_element(start: &BytesStart<'_>, xml_version: XmlVersion) -> bool {
    if !is_valid_xml_name_bytes(start.name().as_ref()) {
        return false;
    }

    let decoder = start.decoder();
    for attr in start.attributes() {
        let Ok(attr) = attr else {
            return false;
        };
        if !is_valid_xml_name_bytes(attr.key.as_ref()) || attr.value.contains(&b'<') {
            return false;
        }
        let Ok(normalized) =
            attr.decoded_and_normalized_value_with(xml_version, decoder, 1, resolve_xml_entity)
        else {
            return false;
        };
        if !normalized.chars().all(is_valid_xml_char) {
            return false;
        }
    }
    true
}

fn validate_xml_decl(decl: &BytesDecl<'_>) -> Option<XmlVersion> {
    let raw = decl.as_ref();
    if raw.contains(&b'<') {
        return None;
    }
    let decl_str = std::str::from_utf8(raw).ok()?;
    if !decl_str.chars().all(is_valid_xml_char) {
        return None;
    }

    let version = decl.xml_version().ok()?;
    let mut stage = 0u8;
    for attr in Attributes::new(decl_str, 3) {
        let attr = attr.ok()?;
        if !is_valid_xml_name_bytes(attr.key.as_ref())
            || attr.value.contains(&b'<')
            || attr.value.contains(&b'&')
        {
            return None;
        }
        let val = attr
            .normalized_value_with(version, 1, resolve_xml_entity)
            .ok()?;
        if !val.chars().all(is_valid_xml_char) {
            return None;
        }
        match attr.key.as_ref() {
            b"version" if stage == 0 => {
                stage = 1;
            }
            b"encoding" if stage == 1 => {
                if !is_valid_xml_encoding_name(&val) {
                    return None;
                }
                stage = 2;
            }
            b"standalone" if matches!(stage, 1 | 2) => {
                if !matches!(val.as_ref(), "yes" | "no") {
                    return None;
                }
                stage = 3;
            }
            _ => return None,
        }
    }

    (stage >= 1).then_some(version)
}

fn validate_pi(target: &[u8], raw: &[u8]) -> bool {
    if target.eq_ignore_ascii_case(b"xml") || !is_valid_xml_name_bytes(target) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    text.chars().all(is_valid_xml_char)
}

fn is_valid_xml_name_bytes(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    !s.is_empty()
        && !bytes
            .iter()
            .any(|&b| matches!(b, b'<' | b'>' | b'&' | b'"' | b'\''))
        && s.chars().all(is_valid_xml_char)
}

fn is_valid_xml_encoding_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

fn resolve_root_element(
    start: &BytesStart<'_>,
    ns: &ResolveResult<'_>,
) -> Option<(RootKind, Option<Vec<u8>>)> {
    let ns_bytes = match ns {
        ResolveResult::Unbound => None,
        ResolveResult::Bound(Namespace(uri))
            if matches!(
                *uri,
                SITEMAP_NS_HTTP | SITEMAP_NS_HTTPS | SITEMAP_NS_GOOGLE_084
            ) =>
        {
            Some(uri.to_vec())
        }
        ResolveResult::Bound(_) | ResolveResult::Unknown(_) => return None,
    };

    let kind = match start.local_name().as_ref() {
        b"urlset" => RootKind::Urlset,
        b"sitemapindex" => RootKind::SitemapIndex,
        _ => return None,
    };

    Some((kind, ns_bytes))
}

fn check_child_ns(ns: &ResolveResult<'_>, root_ns: Option<&[u8]>) -> Result<bool, ()> {
    match (ns, root_ns) {
        (ResolveResult::Unknown(_), _) => Err(()),
        (ResolveResult::Unbound, None) => Ok(true),
        (ResolveResult::Bound(Namespace(uri)), Some(expected)) => Ok(*uri == expected),
        _ => Ok(false),
    }
}

fn resolve_general_ref(reference: &BytesRef<'_>) -> Option<ResolvedRef> {
    if reference.is_char_ref() {
        let ch = reference.resolve_char_ref().ok().flatten()?;
        if !is_valid_xml_char(ch) {
            return None;
        }
        return Some(ResolvedRef::Char(ch));
    }

    let name = reference.decode().ok()?;
    resolve_xml_entity(name.as_ref()).map(ResolvedRef::Str)
}

const fn is_valid_xml_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

fn is_xml_whitespace(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

pub(super) fn is_valid_http_url(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

fn apply_field_value(
    kind: FieldKind,
    value: &str,
    current_url: Option<&mut UrlEntryBuilder>,
    current_sitemap_loc: &mut Option<String>,
) {
    match kind {
        FieldKind::UrlLoc => {
            if let Some(entry) = current_url
                && entry.loc.is_none()
                && is_valid_http_url(value)
            {
                entry.loc = Some(value.to_string());
            }
        }
        FieldKind::UrlLastmod => {
            if let Some(entry) = current_url
                && entry.lastmod.is_none()
                && !value.is_empty()
            {
                entry.lastmod = Some(value.to_string());
            }
        }
        FieldKind::UrlChangefreq => {
            if let Some(entry) = current_url
                && entry.changefreq.is_none()
                && !value.is_empty()
            {
                entry.changefreq = Some(value.to_string());
            }
        }
        FieldKind::UrlPriority => {
            if let Some(entry) = current_url
                && entry.priority.is_none()
                && !value.is_empty()
                && let Ok(priority) = value.parse::<f32>()
                && priority.is_finite()
                && priority >= 0.0
            {
                entry.priority = Some(priority);
            }
        }
        FieldKind::SitemapLoc => {
            if current_sitemap_loc.is_none() && is_valid_http_url(value) {
                *current_sitemap_loc = Some(value.to_string());
            }
        }
    }
}

impl SitemapSpider {
    /// Parse a sitemap XML body into a structured [`SitemapDocument`].
    pub(super) fn parse_sitemap(body: &str) -> SitemapDocument {
        parse_sitemap_document(body)
    }

    /// Extract all `<loc>` URLs from any valid sitemap body (`urlset` or `sitemapindex`).
    #[allow(dead_code)]
    pub(super) fn extract_locs(body: &str) -> Vec<String> {
        match Self::parse_sitemap(body) {
            SitemapDocument::Urlset(entries) => entries.into_iter().map(|e| e.loc).collect(),
            SitemapDocument::SitemapIndex(locs) => locs,
            SitemapDocument::Invalid => Vec::new(),
        }
    }

    /// Parse a urlset sitemap into full `SitemapEntry` records.
    /// Returns an empty `Vec` for `sitemapindex` or invalid documents.
    #[allow(dead_code)]
    pub(crate) fn parse_urlset_entries(body: &str) -> Vec<SitemapEntry> {
        match Self::parse_sitemap(body) {
            SitemapDocument::Urlset(entries) => entries,
            SitemapDocument::SitemapIndex(_) | SitemapDocument::Invalid => Vec::new(),
        }
    }
}
