fn decode_hex(encoded: &str) -> Option<Vec<u8>> {
    if !encoded.is_ascii() || !encoded.len().is_multiple_of(2) {
        return None;
    }
    (0..encoded.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&encoded[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ProbeNotification {
    pub(super) sequence: Option<u32>,
    pub(super) kind: String,
    pub(super) probe_us: u64,
    pub(super) bytes: Vec<u8>,
}

pub(super) fn parse_probe_notification(line: &str) -> Option<ProbeNotification> {
    if let Some(body) = line.strip_prefix("@N:") {
        let mut fields = body.split(':');
        let first = fields.next()?;
        let (sequence, kind) = if matches!(first, "k" | "m" | "c") {
            (None, first)
        } else {
            (Some(u32::from_str_radix(first, 16).ok()?), fields.next()?)
        };
        let probe_us = u64::from_str_radix(fields.next()?, 16).ok()?;
        let encoded = fields.next()?;
        if fields.next().is_some() {
            return None;
        }
        let kind = match kind {
            "k" => "keyboard",
            "m" => "mouse",
            "c" => "consumer",
            _ => return None,
        }
        .to_owned();
        return Some(ProbeNotification {
            sequence,
            kind,
            probe_us,
            bytes: decode_hex(encoded)?,
        });
    }
    if let Some(body) = line.split_once("@HIDSHIFT-PROBE:N,").map(|parts| parts.1) {
        let mut fields = body.splitn(3, ',');
        let kind = match fields.next()? {
            "k" => "keyboard",
            "m" => "mouse",
            "c" => "consumer",
            _ => return None,
        }
        .to_owned();
        let probe_us = fields.next()?.parse::<u64>().ok()?;
        let encoded = fields.next()?.trim();
        return Some(ProbeNotification {
            sequence: None,
            kind,
            probe_us,
            bytes: decode_hex(encoded)?,
        });
    }
    let marker = "@HIDSHIFT-PROBE:NOTIFY,";
    let body = line.split_once(marker)?.1;
    let mut fields = body.splitn(3, ',');
    let kind = fields.next()?.to_owned();
    let probe_us = fields.next()?.parse::<u64>().ok()?;
    let bytes = fields
        .next()?
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .filter(|field| !field.trim().is_empty())
        .map(|field| u8::from_str_radix(field.trim(), 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(ProbeNotification {
        sequence: None,
        kind,
        probe_us,
        bytes,
    })
}

pub(super) fn parse_probe_clock_response(line: &str) -> Option<(u32, u64)> {
    let body = line.strip_prefix("@T:")?;
    let (sequence, probe_us) = body.split_once(':')?;
    Some((
        u32::from_str_radix(sequence, 16).ok()?,
        u64::from_str_radix(probe_us, 16).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_notification_parser_ignores_logger_prefix() {
        assert_eq!(
            parse_probe_notification(
                "INFO - @HIDSHIFT-PROBE:NOTIFY,keyboard,12345,[00, 00, 04, 00]"
            ),
            Some(ProbeNotification {
                sequence: None,
                kind: "keyboard".into(),
                probe_us: 12345,
                bytes: vec![0, 0, 4, 0],
            })
        );
        assert_eq!(
            parse_probe_notification("@HIDSHIFT-PROBE:N,k,12345,00000400"),
            Some(ProbeNotification {
                sequence: None,
                kind: "keyboard".into(),
                probe_us: 12345,
                bytes: vec![0, 0, 4, 0],
            })
        );
        assert_eq!(parse_probe_notification("@N:k:00000400"), None);
        assert_eq!(
            parse_probe_notification("@N:k:000000000001e240:00000400"),
            Some(ProbeNotification {
                sequence: None,
                kind: "keyboard".into(),
                probe_us: 123456,
                bytes: vec![0, 0, 4, 0],
            })
        );
        assert_eq!(
            parse_probe_notification("@N:0000002a:k:000000000001e240:00000400"),
            Some(ProbeNotification {
                sequence: Some(42),
                kind: "keyboard".into(),
                probe_us: 123456,
                bytes: vec![0, 0, 4, 0],
            })
        );
    }
}
