//! Rewrites the resource attributes of an OTLP export request without decoding the rest of it.
//!
//! Traces, logs and metrics share one outer shape: the request's field 1 repeats a resource
//! envelope (`ResourceSpans`, `ResourceLogs`, `ResourceMetrics`), whose field 1 is the `Resource`,
//! whose field 1 repeats `KeyValue` attributes. Only those attributes are touched: the stamped keys
//! are removed and written again with the platform's values, and every other byte is copied
//! as it came, so spans, log records and fields this code does not know survive unchanged.
//!
//! Working on the wire keeps the ingest off a second `prost` version (the generated OTLP types
//! are built against an older one than the workspace's).
//!
//! Protobuf JSON is the other OTLP encoding; [`stamp_json`] does the same to it.

/// Protobuf wire types (`https://protobuf.dev/programming-guides/encoding/`).
const VARINT: u8 = 0;
const FIXED64: u8 = 1;
const LEN: u8 = 2;
const FIXED32: u8 = 5;

/// Field 1 at every level this rewrite walks: the resource envelopes, the resource, its
/// attributes, a `KeyValue`'s key and an `AnyValue`'s string.
const FIELD_ONE: u32 = 1;
/// A `KeyValue`'s value field.
const KEY_VALUE_VALUE: u32 = 2;

/// The JSON request keys holding the resource envelopes, one per signal.
const JSON_ENVELOPE_KEYS: [&str; 3] = ["resourceSpans", "resourceLogs", "resourceMetrics"];

/// `body` with every resource carrying exactly `attrs` for those keys.
pub fn stamp_protobuf(body: &[u8], attrs: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(body.len() + 64);
    for field in Fields::new(body) {
        let field = field?;
        if field.number == FIELD_ONE && field.wire_type == LEN {
            write_len_field(&mut out, FIELD_ONE, &stamp_envelope(field.payload, attrs)?);
        } else {
            out.extend_from_slice(field.raw);
        }
    }
    Ok(out)
}

/// One resource envelope with its resource stamped; a resource is added when it has none.
fn stamp_envelope(envelope: &[u8], attrs: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(envelope.len() + 64);
    let mut stamped = false;
    for field in Fields::new(envelope) {
        let field = field?;
        if field.number == FIELD_ONE && field.wire_type == LEN {
            write_len_field(&mut out, FIELD_ONE, &stamp_resource(field.payload, attrs)?);
            stamped = true;
        } else {
            out.extend_from_slice(field.raw);
        }
    }
    if !stamped {
        let mut with_resource = Vec::with_capacity(out.len() + 64);
        write_len_field(&mut with_resource, FIELD_ONE, &stamp_resource(&[], attrs)?);
        with_resource.extend_from_slice(&out);
        return Ok(with_resource);
    }
    Ok(out)
}

fn stamp_resource(resource: &[u8], attrs: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(resource.len() + 64);
    for field in Fields::new(resource) {
        let field = field?;
        let is_attribute = field.number == FIELD_ONE && field.wire_type == LEN;
        if is_attribute && key_of(field.payload)?.is_some_and(|key| stamps(attrs, key)) {
            continue;
        }
        out.extend_from_slice(field.raw);
    }
    for (key, value) in attrs {
        write_len_field(&mut out, FIELD_ONE, &key_value(key, value));
    }
    Ok(out)
}

fn stamps(attrs: &[(&str, &str)], key: &[u8]) -> bool {
    attrs.iter().any(|(stamped, _)| stamped.as_bytes() == key)
}

/// A `KeyValue`'s key, if it has one.
fn key_of(key_value: &[u8]) -> Result<Option<&[u8]>, String> {
    for field in Fields::new(key_value) {
        let field = field?;
        if field.number == FIELD_ONE && field.wire_type == LEN {
            return Ok(Some(field.payload));
        }
    }
    Ok(None)
}

/// `KeyValue { key, value: AnyValue { string_value } }`.
fn key_value(key: &str, value: &str) -> Vec<u8> {
    let mut any_value = Vec::new();
    write_len_field(&mut any_value, FIELD_ONE, value.as_bytes());
    let mut out = Vec::new();
    write_len_field(&mut out, FIELD_ONE, key.as_bytes());
    write_len_field(&mut out, KEY_VALUE_VALUE, &any_value);
    out
}

// ─── Wire format ─────────────────────────────────────────────────────────────

struct Field<'a> {
    number: u32,
    wire_type: u8,
    /// The field's content: a length-delimited field's bytes, empty otherwise.
    payload: &'a [u8],
    /// The whole field as it came, tag included.
    raw: &'a [u8],
}

/// The fields of one message, in order.
struct Fields<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Fields<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self
                .buf
                .get(self.pos)
                .ok_or("truncated varint in OTLP body")?;
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("varint too long in OTLP body".into())
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.buf.len())
            .ok_or("truncated field in OTLP body")?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn next_field(&mut self) -> Result<Field<'a>, String> {
        let start = self.pos;
        let tag = self.read_varint()?;
        let wire_type = (tag & 0x7) as u8;
        let number = u32::try_from(tag >> 3).map_err(|_| "field number out of range")?;
        let payload = match wire_type {
            VARINT => {
                self.read_varint()?;
                &[][..]
            }
            FIXED64 => {
                self.take(8)?;
                &[][..]
            }
            FIXED32 => {
                self.take(4)?;
                &[][..]
            }
            LEN => {
                let len = usize::try_from(self.read_varint()?)
                    .map_err(|_| "field length out of range")?;
                self.take(len)?
            }
            other => {
                return Err(format!(
                    "unsupported protobuf wire type {other} in OTLP body"
                ));
            }
        };
        Ok(Field {
            number,
            wire_type,
            payload,
            raw: &self.buf[start..self.pos],
        })
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<Field<'a>, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let field = self.next_field();
        if field.is_err() {
            // Stop after an error: the rest of the buffer cannot be framed.
            self.pos = self.buf.len();
        }
        Some(field)
    }
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn write_len_field(out: &mut Vec<u8>, number: u32, payload: &[u8]) {
    write_varint(out, (u64::from(number) << 3) | u64::from(LEN));
    write_varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

// ─── JSON ────────────────────────────────────────────────────────────────────

/// The JSON encoding's counterpart of [`stamp_protobuf`].
pub fn stamp_json(body: &[u8], attrs: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut request: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid OTLP JSON: {e}"))?;
    for key in JSON_ENVELOPE_KEYS {
        let Some(envelopes) = request.get_mut(key).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for envelope in envelopes {
            let resource = envelope
                .as_object_mut()
                .ok_or("OTLP JSON resource envelope is not an object")?
                .entry("resource")
                .or_insert_with(|| serde_json::json!({}));
            let attributes = resource
                .as_object_mut()
                .ok_or("OTLP JSON resource is not an object")?
                .entry("attributes")
                .or_insert_with(|| serde_json::json!([]));
            let list = attributes
                .as_array_mut()
                .ok_or("OTLP JSON resource attributes are not a list")?;
            list.retain(|attr| {
                !attr["key"]
                    .as_str()
                    .is_some_and(|key| stamps(attrs, key.as_bytes()))
            });
            list.extend(attrs.iter().map(
                |(key, value)| serde_json::json!({ "key": key, "value": { "stringValue": value } }),
            ));
        }
    }
    serde_json::to_vec(&request).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAMP: [(&str, &str); 2] = [("service.name", "real"), ("nasiko.agent.uuid", "u-1")];

    /// A span: `Span { name = 5 }`, inside `ScopeSpans { spans = 2 }`.
    fn scope_spans(span_name: &str) -> Vec<u8> {
        let mut span = Vec::new();
        write_len_field(&mut span, 5, span_name.as_bytes());
        let mut scope = Vec::new();
        write_len_field(&mut scope, 2, &span);
        scope
    }

    fn request(resource_attrs: &[(&str, &str)], span_name: &str) -> Vec<u8> {
        let mut resource = Vec::new();
        for (key, value) in resource_attrs {
            write_len_field(&mut resource, 1, &key_value(key, value));
        }
        let mut envelope = Vec::new();
        write_len_field(&mut envelope, 1, &resource);
        write_len_field(&mut envelope, 2, &scope_spans(span_name));
        let mut body = Vec::new();
        write_len_field(&mut body, 1, &envelope);
        body
    }

    /// Every resource attribute of every envelope, as (key, string value).
    fn resource_attrs(body: &[u8]) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for envelope in Fields::new(body).map(Result::unwrap) {
            for resource in Fields::new(envelope.payload)
                .map(Result::unwrap)
                .filter(|f| f.number == 1)
            {
                for attr in Fields::new(resource.payload).map(Result::unwrap) {
                    let mut key = String::new();
                    let mut value = String::new();
                    for part in Fields::new(attr.payload).map(Result::unwrap) {
                        match part.number {
                            1 => key = String::from_utf8(part.payload.to_vec()).unwrap(),
                            2 => {
                                let any = Fields::new(part.payload).next().unwrap().unwrap();
                                value = String::from_utf8(any.payload.to_vec()).unwrap();
                            }
                            _ => {}
                        }
                    }
                    found.push((key, value));
                }
            }
        }
        found
    }

    #[test]
    fn a_claimed_identity_is_replaced_and_everything_else_is_kept() {
        let body = request(
            &[("service.name", "impostor"), ("host.name", "box-1")],
            "llm.call",
        );

        let stamped = stamp_protobuf(&body, &STAMP).unwrap();

        let attrs = resource_attrs(&stamped);
        assert!(attrs.contains(&("host.name".into(), "box-1".into())));
        assert!(attrs.contains(&("service.name".into(), "real".into())));
        assert!(attrs.contains(&("nasiko.agent.uuid".into(), "u-1".into())));
        assert!(!attrs.iter().any(|(_, v)| v == "impostor"));
        // The spans ride through byte for byte.
        let span_bytes = scope_spans("llm.call");
        assert!(stamped.windows(span_bytes.len()).any(|w| w == span_bytes));
    }

    #[test]
    fn an_envelope_without_a_resource_gets_one() {
        let mut envelope = Vec::new();
        write_len_field(&mut envelope, 2, &scope_spans("s"));
        let mut body = Vec::new();
        write_len_field(&mut body, 1, &envelope);

        let attrs = resource_attrs(&stamp_protobuf(&body, &STAMP).unwrap());

        assert_eq!(attrs.len(), 2);
    }

    #[test]
    fn a_truncated_body_is_refused() {
        let body = request(&[("a", "b")], "s");
        assert!(stamp_protobuf(&body[..body.len() - 3], &STAMP).is_err());
    }

    #[test]
    fn json_resources_are_stamped_the_same_way() {
        let body = serde_json::json!({"resourceLogs": [
            {"resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": "impostor"}},
                {"key": "host.name", "value": {"stringValue": "box-1"}},
            ]}, "scopeLogs": [{"logRecords": [{"body": {"stringValue": "hi"}}]}]},
            {"scopeLogs": []},
        ]});

        let stamped: serde_json::Value =
            serde_json::from_slice(&stamp_json(body.to_string().as_bytes(), &STAMP).unwrap())
                .unwrap();

        let first = &stamped["resourceLogs"][0];
        let keys: Vec<&str> = first["resource"]["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["host.name", "service.name", "nasiko.agent.uuid"]);
        assert_eq!(
            first["scopeLogs"][0]["logRecords"][0]["body"]["stringValue"],
            "hi"
        );
        assert_eq!(
            stamped["resourceLogs"][1]["resource"]["attributes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}
