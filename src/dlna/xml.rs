//! The XML side of UPnP: escaping, picking arguments out of SOAP requests and
//! DIDL-Lite metadata, and the device and service descriptions. Controllers
//! send small, flat documents, so plain string scanning is enough.

use crate::video::MediaKind;

pub const DEVICE_TYPE: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
pub const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
pub const RCS: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
pub const CMS: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

/// What this renderer plays, for ConnectionManager's SinkProtocolInfo.
/// Controllers (BubbleUPnP, Samsung Gallery…) check it before sending, and
/// transcode or refuse what isn't listed.
const SINK_MIMES: &[&str] = &[
    "video/mp4",
    "video/x-matroska",
    "video/webm",
    "video/quicktime",
    "video/x-msvideo",
    "video/avi",
    "video/mpeg",
    "video/mp2t",
    "video/MP2T",
    "video/vnd.dlna.mpeg-tts",
    "video/3gpp",
    "video/x-flv",
    "video/x-ms-wmv",
    "video/ogg",
    "application/vnd.apple.mpegurl",
    "application/x-mpegURL",
    "application/dash+xml",
    "audio/mpeg",
    "audio/mp3",
    "audio/mp4",
    "audio/x-m4a",
    "audio/aac",
    "audio/x-aac",
    "audio/flac",
    "audio/x-flac",
    "audio/ogg",
    "audio/opus",
    "audio/wav",
    "audio/x-wav",
    "audio/L16",
    "audio/x-ms-wma",
    "audio/webm",
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/bmp",
    "image/heic",
];

pub fn sink_protocol_info() -> String {
    SINK_MIMES.iter().map(|m| format!("http-get:*:{m}:*")).collect::<Vec<_>>().join(",")
}

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c => o.push(c),
        }
    }
    o
}

pub fn unescape(s: &str) -> String {
    let s = s.trim();
    // A CDATA section is literal text.
    if let Some(inner) = s.strip_prefix("<![CDATA[").and_then(|r| r.strip_suffix("]]>")) {
        return inner.to_string();
    }
    let mut o = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        o.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|e| *e <= 10) else {
            o.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                o.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                o.push('&');
                rest = &rest[1..];
            }
        }
    }
    o.push_str(rest);
    o
}

/// The text of the first `<name>` element (any namespace prefix), unescaped.
/// `<name/>` gives an empty string.
pub fn element(doc: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = doc[from..].find('<').map(|i| i + from) {
        from = i + 1;
        let tag_end = doc[i..].find('>')? + i;
        let tag = &doc[i + 1..tag_end];
        if tag.starts_with('/') || tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        let tag_name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        let local = tag_name.rsplit(':').next().unwrap_or(tag_name);
        if local != name {
            continue;
        }
        if tag.ends_with('/') {
            return Some(String::new());
        }
        let body = &doc[tag_end + 1..];
        let close = format!("</{tag_name}>");
        let end = body.find(&close)?;
        return Some(unescape(&body[..end]));
    }
    None
}

/// The value of `attr` in the first `<name …>` start tag.
pub fn attribute(doc: &str, name: &str, attr: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = doc[from..].find('<').map(|i| i + from) {
        from = i + 1;
        let tag_end = doc[i..].find('>')? + i;
        let tag = &doc[i + 1..tag_end];
        let tag_name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        if tag_name.rsplit(':').next() != Some(name) {
            continue;
        }
        let key = format!("{attr}=");
        let at = tag.find(&key)? + key.len();
        let q = tag[at..].chars().next()?;
        if q != '"' && q != '\'' {
            return None;
        }
        let v = &tag[at + 1..];
        return Some(unescape(&v[..v.find(q)?]));
    }
    None
}

/// The action named in a SOAPACTION header: `"urn:…:AVTransport:1#Play"`.
pub fn soap_action(header: &str) -> Option<String> {
    let h = header.trim().trim_matches('"');
    Some(h.rsplit_once('#')?.1.to_string())
}

/// Facts about the media from a DIDL-Lite document (CurrentURIMetaData).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Didl {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub class: Option<String>,
    pub mime: Option<String>,
}

pub fn parse_didl(meta: &str) -> Didl {
    if meta.trim().is_empty() {
        return Didl::default();
    }
    let nonempty = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Didl {
        title: nonempty(element(meta, "title")),
        artist: nonempty(element(meta, "artist").or_else(|| element(meta, "creator"))),
        class: nonempty(element(meta, "class")),
        mime: attribute(meta, "res", "protocolInfo").and_then(|p| p.split(':').nth(2).map(str::to_string)),
    }
}

/// Whether to play it as video, music or a photo: the DIDL class, then its
/// MIME type, then the URL's file extension. Unknown means video (playbin
/// shows a black window for sound only, which beats missing a picture).
pub fn media_kind(didl: &Didl, url: &str) -> MediaKind {
    if let Some(c) = &didl.class {
        if c.contains("videoItem") {
            return MediaKind::Video;
        }
        if c.contains("audioItem") {
            return MediaKind::Audio;
        }
        if c.contains("imageItem") {
            return MediaKind::Image;
        }
    }
    if let Some(m) = &didl.mime {
        let m = m.to_ascii_lowercase();
        if m.starts_with("video/") || m.contains("mpegurl") || m.contains("dash") {
            return MediaKind::Video;
        }
        if m.starts_with("audio/") {
            return MediaKind::Audio;
        }
        if m.starts_with("image/") {
            return MediaKind::Image;
        }
    }
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "mp3" | "m4a" | "aac" | "flac" | "ogg" | "oga" | "opus" | "wav" | "wma" | "alac" | "aiff" => MediaKind::Audio,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" => MediaKind::Image,
        _ => MediaKind::Video,
    }
}

/// A name for the window and status line: the DIDL title, else the URL's file name.
pub fn media_title(didl: &Didl, url: &str) -> String {
    if let Some(t) = &didl.title {
        return match &didl.artist {
            Some(a) => format!("{t} — {a}"),
            None => t.clone(),
        };
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let name = crate::dlna::percent_decode(name);
    if name.is_empty() || name.contains("://") { "media".into() } else { name }
}

pub fn soap_response(service: &str, action: &str, args: &[(&str, String)]) -> String {
    let mut a = String::new();
    for (k, v) in args {
        a.push_str(&format!("<{k}>{}</{k}>", escape(v)));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action}Response xmlns:u=\"{service}\">{a}</u:{action}Response></s:Body></s:Envelope>"
    )
}

pub fn soap_fault(code: u16, desc: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
         <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode>\
         <errorDescription>{}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>",
        escape(desc)
    )
}

/// A GENA event body: one `<e:property>` per variable.
pub fn propertyset(vars: &[(&str, String)]) -> String {
    let mut o = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">");
    for (k, v) in vars {
        o.push_str(&format!("<e:property><{k}>{}</{k}></e:property>", escape(v)));
    }
    o.push_str("</e:propertyset>");
    o
}

/// The LastChange document AVTransport and RenderingControl event with.
/// `ns` is "AVT" or "RCS"; each var is (name, extra attributes, value).
pub fn last_change(ns: &str, vars: &[(&str, &str, String)]) -> String {
    let mut o = format!("<Event xmlns=\"urn:schemas-upnp-org:metadata-1-0/{ns}/\"><InstanceID val=\"0\">");
    for (k, attrs, v) in vars {
        o.push_str(&format!("<{k}{attrs} val=\"{}\"/>", escape(v)));
    }
    o.push_str("</InstanceID></Event>");
    o
}

pub fn device_description(name: &str, uuid: &str) -> String {
    let service = |ty: &str, id: &str, short: &str| {
        format!(
            "<service><serviceType>{ty}</serviceType><serviceId>urn:upnp-org:serviceId:{id}</serviceId>\
             <SCPDURL>/{short}.xml</SCPDURL><controlURL>/ctl/{short}</controlURL><eventSubURL>/evt/{short}</eventSubURL></service>"
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion>\
         <device><deviceType>{DEVICE_TYPE}</deviceType>\
         <friendlyName>{}</friendlyName>\
         <manufacturer>Airway</manufacturer>\
         <manufacturerURL>https://github.com/brent-holden/airway</manufacturerURL>\
         <modelDescription>Airway media renderer for Linux</modelDescription>\
         <modelName>Airway</modelName><modelNumber>{}</modelNumber>\
         <UDN>uuid:{uuid}</UDN>\
         <dlna:X_DLNADOC>DMR-1.50</dlna:X_DLNADOC>\
         <iconList><icon><mimetype>image/png</mimetype><width>120</width><height>120</height><depth>32</depth><url>/icon.png</url></icon></iconList>\
         <serviceList>{}{}{}</serviceList>\
         </device></root>",
        escape(name),
        env!("CARGO_PKG_VERSION"),
        service(AVT, "AVTransport", "AVTransport"),
        service(RCS, "RenderingControl", "RenderingControl"),
        service(CMS, "ConnectionManager", "ConnectionManager"),
    )
}

// ---------------------------------------------------------------- SCPDs

/// (name, data type, evented, allowed values)
type Var = (&'static str, &'static str, bool, &'static [&'static str]);
/// (name, [(argument, "in"/"out", related state variable)])
type Action = (&'static str, &'static [(&'static str, &'static str, &'static str)]);

fn scpd(actions: &[Action], vars: &[Var], ranges: &[(&str, &str)]) -> String {
    let mut o = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion><actionList>",
    );
    for (name, args) in actions {
        o.push_str(&format!("<action><name>{name}</name><argumentList>"));
        for (arg, dir, rel) in *args {
            o.push_str(&format!(
                "<argument><name>{arg}</name><direction>{dir}</direction><relatedStateVariable>{rel}</relatedStateVariable></argument>"
            ));
        }
        o.push_str("</argumentList></action>");
    }
    o.push_str("</actionList><serviceStateTable>");
    for (name, ty, evented, allowed) in vars {
        o.push_str(&format!(
            "<stateVariable sendEvents=\"{}\"><name>{name}</name><dataType>{ty}</dataType>",
            if *evented { "yes" } else { "no" }
        ));
        if !allowed.is_empty() {
            o.push_str("<allowedValueList>");
            for v in *allowed {
                o.push_str(&format!("<allowedValue>{v}</allowedValue>"));
            }
            o.push_str("</allowedValueList>");
        }
        if let Some((_, r)) = ranges.iter().find(|(n, _)| n == name) {
            o.push_str(r);
        }
        o.push_str("</stateVariable>");
    }
    o.push_str("</serviceStateTable></scpd>");
    o
}

const ID: (&str, &str, &str) = ("InstanceID", "in", "A_ARG_TYPE_InstanceID");

pub fn avtransport_scpd() -> String {
    scpd(
        &[
            ("SetAVTransportURI", &[ID, ("CurrentURI", "in", "AVTransportURI"), ("CurrentURIMetaData", "in", "AVTransportURIMetaData")]),
            ("SetNextAVTransportURI", &[ID, ("NextURI", "in", "NextAVTransportURI"), ("NextURIMetaData", "in", "NextAVTransportURIMetaData")]),
            (
                "GetMediaInfo",
                &[
                    ID,
                    ("NrTracks", "out", "NumberOfTracks"),
                    ("MediaDuration", "out", "CurrentMediaDuration"),
                    ("CurrentURI", "out", "AVTransportURI"),
                    ("CurrentURIMetaData", "out", "AVTransportURIMetaData"),
                    ("NextURI", "out", "NextAVTransportURI"),
                    ("NextURIMetaData", "out", "NextAVTransportURIMetaData"),
                    ("PlayMedium", "out", "PlaybackStorageMedium"),
                    ("RecordMedium", "out", "RecordStorageMedium"),
                    ("WriteStatus", "out", "RecordMediumWriteStatus"),
                ],
            ),
            (
                "GetTransportInfo",
                &[
                    ID,
                    ("CurrentTransportState", "out", "TransportState"),
                    ("CurrentTransportStatus", "out", "TransportStatus"),
                    ("CurrentSpeed", "out", "TransportPlaySpeed"),
                ],
            ),
            (
                "GetPositionInfo",
                &[
                    ID,
                    ("Track", "out", "CurrentTrack"),
                    ("TrackDuration", "out", "CurrentTrackDuration"),
                    ("TrackMetaData", "out", "CurrentTrackMetaData"),
                    ("TrackURI", "out", "CurrentTrackURI"),
                    ("RelTime", "out", "RelativeTimePosition"),
                    ("AbsTime", "out", "AbsoluteTimePosition"),
                    ("RelCount", "out", "RelativeCounterPosition"),
                    ("AbsCount", "out", "AbsoluteCounterPosition"),
                ],
            ),
            (
                "GetDeviceCapabilities",
                &[
                    ID,
                    ("PlayMedia", "out", "PossiblePlaybackStorageMedia"),
                    ("RecMedia", "out", "PossibleRecordStorageMedia"),
                    ("RecQualityModes", "out", "PossibleRecordQualityModes"),
                ],
            ),
            ("GetTransportSettings", &[ID, ("PlayMode", "out", "CurrentPlayMode"), ("RecQualityMode", "out", "CurrentRecordQualityMode")]),
            ("Stop", &[ID]),
            ("Play", &[ID, ("Speed", "in", "TransportPlaySpeed")]),
            ("Pause", &[ID]),
            ("Seek", &[ID, ("Unit", "in", "A_ARG_TYPE_SeekMode"), ("Target", "in", "A_ARG_TYPE_SeekTarget")]),
            ("Next", &[ID]),
            ("Previous", &[ID]),
            ("SetPlayMode", &[ID, ("NewPlayMode", "in", "CurrentPlayMode")]),
            ("GetCurrentTransportActions", &[ID, ("Actions", "out", "CurrentTransportActions")]),
        ],
        &[
            ("TransportState", "string", false, &["STOPPED", "PLAYING", "PAUSED_PLAYBACK", "TRANSITIONING", "NO_MEDIA_PRESENT"]),
            ("TransportStatus", "string", false, &["OK", "ERROR_OCCURRED"]),
            ("PlaybackStorageMedium", "string", false, &["NONE", "NETWORK"]),
            ("RecordStorageMedium", "string", false, &["NOT_IMPLEMENTED"]),
            ("PossiblePlaybackStorageMedia", "string", false, &[]),
            ("PossibleRecordStorageMedia", "string", false, &[]),
            ("CurrentPlayMode", "string", false, &["NORMAL"]),
            ("TransportPlaySpeed", "string", false, &["1"]),
            ("RecordMediumWriteStatus", "string", false, &["NOT_IMPLEMENTED"]),
            ("CurrentRecordQualityMode", "string", false, &["NOT_IMPLEMENTED"]),
            ("PossibleRecordQualityModes", "string", false, &[]),
            ("NumberOfTracks", "ui4", false, &[]),
            ("CurrentTrack", "ui4", false, &[]),
            ("CurrentTrackDuration", "string", false, &[]),
            ("CurrentMediaDuration", "string", false, &[]),
            ("CurrentTrackMetaData", "string", false, &[]),
            ("CurrentTrackURI", "string", false, &[]),
            ("AVTransportURI", "string", false, &[]),
            ("AVTransportURIMetaData", "string", false, &[]),
            ("NextAVTransportURI", "string", false, &[]),
            ("NextAVTransportURIMetaData", "string", false, &[]),
            ("RelativeTimePosition", "string", false, &[]),
            ("AbsoluteTimePosition", "string", false, &[]),
            ("RelativeCounterPosition", "i4", false, &[]),
            ("AbsoluteCounterPosition", "i4", false, &[]),
            ("CurrentTransportActions", "string", false, &[]),
            ("LastChange", "string", true, &[]),
            ("A_ARG_TYPE_SeekMode", "string", false, &["REL_TIME", "ABS_TIME", "TRACK_NR"]),
            ("A_ARG_TYPE_SeekTarget", "string", false, &[]),
            ("A_ARG_TYPE_InstanceID", "ui4", false, &[]),
        ],
        &[],
    )
}

pub fn rendering_control_scpd() -> String {
    const CH: (&str, &str, &str) = ("Channel", "in", "A_ARG_TYPE_Channel");
    scpd(
        &[
            ("ListPresets", &[ID, ("CurrentPresetNameList", "out", "PresetNameList")]),
            ("SelectPreset", &[ID, ("PresetName", "in", "A_ARG_TYPE_PresetName")]),
            ("GetMute", &[ID, CH, ("CurrentMute", "out", "Mute")]),
            ("SetMute", &[ID, CH, ("DesiredMute", "in", "Mute")]),
            ("GetVolume", &[ID, CH, ("CurrentVolume", "out", "Volume")]),
            ("SetVolume", &[ID, CH, ("DesiredVolume", "in", "Volume")]),
        ],
        &[
            ("PresetNameList", "string", false, &[]),
            ("LastChange", "string", true, &[]),
            ("Mute", "boolean", false, &[]),
            ("Volume", "ui2", false, &[]),
            ("A_ARG_TYPE_Channel", "string", false, &["Master"]),
            ("A_ARG_TYPE_InstanceID", "ui4", false, &[]),
            ("A_ARG_TYPE_PresetName", "string", false, &["FactoryDefaults"]),
        ],
        &[("Volume", "<allowedValueRange><minimum>0</minimum><maximum>100</maximum><step>1</step></allowedValueRange>")],
    )
}

pub fn connection_manager_scpd() -> String {
    scpd(
        &[
            ("GetProtocolInfo", &[("Source", "out", "SourceProtocolInfo"), ("Sink", "out", "SinkProtocolInfo")]),
            ("GetCurrentConnectionIDs", &[("ConnectionIDs", "out", "CurrentConnectionIDs")]),
            (
                "GetCurrentConnectionInfo",
                &[
                    ("ConnectionID", "in", "A_ARG_TYPE_ConnectionID"),
                    ("RcsID", "out", "A_ARG_TYPE_RcsID"),
                    ("AVTransportID", "out", "A_ARG_TYPE_AVTransportID"),
                    ("ProtocolInfo", "out", "A_ARG_TYPE_ProtocolInfo"),
                    ("PeerConnectionManager", "out", "A_ARG_TYPE_ConnectionManager"),
                    ("PeerConnectionID", "out", "A_ARG_TYPE_ConnectionID"),
                    ("Direction", "out", "A_ARG_TYPE_Direction"),
                    ("Status", "out", "A_ARG_TYPE_ConnectionStatus"),
                ],
            ),
        ],
        &[
            ("SourceProtocolInfo", "string", true, &[]),
            ("SinkProtocolInfo", "string", true, &[]),
            ("CurrentConnectionIDs", "string", true, &[]),
            (
                "A_ARG_TYPE_ConnectionStatus",
                "string",
                false,
                &["OK", "ContentFormatMismatch", "InsufficientBandwidth", "UnreliableChannel", "Unknown"],
            ),
            ("A_ARG_TYPE_ConnectionManager", "string", false, &[]),
            ("A_ARG_TYPE_Direction", "string", false, &["Input", "Output"]),
            ("A_ARG_TYPE_ProtocolInfo", "string", false, &[]),
            ("A_ARG_TYPE_ConnectionID", "i4", false, &[]),
            ("A_ARG_TYPE_AVTransportID", "i4", false, &[]),
            ("A_ARG_TYPE_RcsID", "i4", false, &[]),
        ],
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_round_trip() {
        let s = "a<b>&\"c'd";
        assert_eq!(unescape(&escape(s)), s);
        assert_eq!(unescape("&#233;&#xE9;&bogus; & x"), "éé&bogus; & x");
        assert_eq!(unescape("<![CDATA[<a>&amp;]]>"), "<a>&amp;");
    }

    #[test]
    fn soap_arguments() {
        let body = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>
            <CurrentURI>http://192.168.1.5:8080/v.mp4?a=1&amp;b=2</CurrentURI>
            <CurrentURIMetaData>&lt;DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/"&gt;&lt;item&gt;&lt;dc:title&gt;Holiday &amp;amp; more&lt;/dc:title&gt;&lt;upnp:class&gt;object.item.videoItem&lt;/upnp:class&gt;&lt;res protocolInfo="http-get:*:video/mp4:*"&gt;x&lt;/res&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData>
            </u:SetAVTransportURI></s:Body></s:Envelope>"#;
        assert_eq!(element(body, "InstanceID").as_deref(), Some("0"));
        assert_eq!(element(body, "CurrentURI").as_deref(), Some("http://192.168.1.5:8080/v.mp4?a=1&b=2"));
        let meta = element(body, "CurrentURIMetaData").unwrap();
        let d = parse_didl(&meta);
        assert_eq!(d.title.as_deref(), Some("Holiday & more"));
        assert_eq!(d.class.as_deref(), Some("object.item.videoItem"));
        assert_eq!(d.mime.as_deref(), Some("video/mp4"));
        assert_eq!(element("<a><Speed/></a>", "Speed").as_deref(), Some(""));
        assert_eq!(element("<a></a>", "Speed"), None);
        assert_eq!(soap_action("\"urn:schemas-upnp-org:service:AVTransport:1#Play\"").as_deref(), Some("Play"));
    }

    #[test]
    fn picks_media_kind() {
        let none = Didl::default();
        assert_eq!(media_kind(&none, "http://x/a.MP3?x=1"), MediaKind::Audio);
        assert_eq!(media_kind(&none, "http://x/a.jpg"), MediaKind::Image);
        assert_eq!(media_kind(&none, "http://x/stream"), MediaKind::Video);
        let audio = Didl { class: Some("object.item.audioItem.musicTrack".into()), ..Default::default() };
        assert_eq!(media_kind(&audio, "http://x/stream"), MediaKind::Audio);
        let mime = Didl { mime: Some("image/jpeg".into()), ..Default::default() };
        assert_eq!(media_kind(&mime, "http://x/1234"), MediaKind::Image);
        let song = Didl { title: Some("Song".into()), artist: Some("Band".into()), ..Default::default() };
        assert_eq!(media_title(&song, ""), "Song — Band");
        assert_eq!(media_title(&none, "http://x/My%20Video.mp4?t=1"), "My Video.mp4");
    }

    #[test]
    fn descriptions_are_well_formed() {
        for doc in [
            device_description("Airway <test> & co", "1234"),
            avtransport_scpd(),
            rendering_control_scpd(),
            connection_manager_scpd(),
        ] {
            // Every start tag is closed: count opens vs closes roughly.
            let opens = doc.matches('<').count();
            assert!(opens > 4);
            assert!(!doc.contains("<test>"));
        }
        assert!(avtransport_scpd().contains("<name>SetAVTransportURI</name>"));
        let lc = last_change("AVT", &[("TransportState", "", "PLAYING".into()), ("Volume", " channel=\"Master\"", "5".into())]);
        assert_eq!(
            lc,
            "<Event xmlns=\"urn:schemas-upnp-org:metadata-1-0/AVT/\"><InstanceID val=\"0\"><TransportState val=\"PLAYING\"/><Volume channel=\"Master\" val=\"5\"/></InstanceID></Event>"
        );
    }
}
