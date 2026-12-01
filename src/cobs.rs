use heapless::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CobsError {
    Capacity,
    Malformed,
}

pub(crate) fn encode<const N: usize>(source: &[u8]) -> Result<Vec<u8, N>, CobsError> {
    let mut encoded = Vec::new();
    let mut code_index = 0;
    encoded.push(0).map_err(|_| CobsError::Capacity)?;
    let mut code = 1u8;
    for &byte in source {
        if byte == 0 {
            encoded[code_index] = code;
            code_index = encoded.len();
            encoded.push(0).map_err(|_| CobsError::Capacity)?;
            code = 1;
        } else {
            encoded.push(byte).map_err(|_| CobsError::Capacity)?;
            code += 1;
            if code == 0xff {
                encoded[code_index] = code;
                code_index = encoded.len();
                encoded.push(0).map_err(|_| CobsError::Capacity)?;
                code = 1;
            }
        }
    }
    encoded[code_index] = code;
    Ok(encoded)
}

pub(crate) fn decode<const N: usize>(encoded: &[u8]) -> Result<Vec<u8, N>, CobsError> {
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < encoded.len() {
        let code = encoded[index] as usize;
        if code == 0 || index + code > encoded.len() + 1 {
            return Err(CobsError::Malformed);
        }
        index += 1;
        let end = index + code - 1;
        decoded
            .extend_from_slice(&encoded[index..end])
            .map_err(|_| CobsError::Capacity)?;
        index = end;
        if code != 0xff && index < encoded.len() {
            decoded.push(0).map_err(|_| CobsError::Capacity)?;
        }
    }
    Ok(decoded)
}
