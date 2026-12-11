use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// Chrome native messaging: u32 length in native byte order. Every release target is little-endian.
const _: () = assert!(cfg!(target_endian = "little"));

pub struct FrameLimit {
    pub name: &'static str,
    pub bytes: usize,
}

impl FrameLimit {
    pub fn check(&self, len: usize) -> Result<()> {
        if len > self.bytes {
            bail!(
                "{}={} exceeded: frame is {len} bytes",
                self.name,
                self.bytes
            );
        }
        Ok(())
    }
}

/// Reads one `u32 LE length + JSON` frame. `Ok(None)` on clean EOF before a header.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    limit: &FrameLimit,
) -> Result<Option<Value>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        let n = r.read(&mut header[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            bail!("truncated frame: EOF after {filled} of 4 header bytes");
        }
        filled += n;
    }
    let len = u32::from_le_bytes(header) as usize;
    limit.check(len)?;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)
        .await
        .with_context(|| format!("truncated frame: expected {len} body bytes"))?;
    Ok(Some(
        serde_json::from_slice(&body).context("frame body is not JSON")?,
    ))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    v: &Value,
    limit: &FrameLimit,
) -> Result<()> {
    let body = serde_json::to_vec(v)?;
    limit.check(body.len())?;
    w.write_all(&(body.len() as u32).to_le_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    const SMALL: FrameLimit = FrameLimit {
        name: "test_frame_bytes",
        bytes: 32,
    };

    #[tokio::test]
    async fn round_trips_a_frame_as_u32_le_length_plus_json() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"id": 1}), &SMALL)
            .await
            .unwrap();
        assert_eq!(&buf[..4], &8u32.to_le_bytes());
        assert_eq!(&buf[4..], br#"{"id":1}"#);
        let back = read_frame(&mut buf.as_slice(), &SMALL).await.unwrap();
        assert_eq!(back, Some(json!({"id": 1})));
    }

    #[tokio::test]
    async fn returns_none_on_clean_eof() {
        let empty: &[u8] = &[];
        assert_eq!(read_frame(&mut &*empty, &SMALL).await.unwrap(), None);
    }

    #[tokio::test]
    async fn errors_on_eof_mid_frame() {
        let mut buf = 10u32.to_le_bytes().to_vec();
        buf.extend_from_slice(b"{\"a\"");
        let err = read_frame(&mut buf.as_slice(), &SMALL).await.unwrap_err();
        assert!(format!("{err:#}").contains("truncated frame"), "{err:#}");
    }

    #[tokio::test]
    async fn write_over_limit_names_budget_limit_and_ask() {
        let mut buf = Vec::new();
        let big = json!({"s": "x".repeat(40)});
        let err = write_frame(&mut buf, &big, &SMALL).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("test_frame_bytes=32"), "{msg}");
        assert!(msg.contains("frame is 48 bytes"), "{msg}");
        assert!(buf.is_empty(), "nothing written past the limit");
    }

    #[tokio::test]
    async fn read_over_limit_names_budget_without_allocating() {
        let mut buf = Vec::new();
        buf.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        let err = read_frame(&mut buf.as_slice(), &SMALL).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("test_frame_bytes=32"), "{msg}");
        assert!(
            msg.contains(&format!("frame is {} bytes", u32::MAX)),
            "{msg}"
        );
    }
}
