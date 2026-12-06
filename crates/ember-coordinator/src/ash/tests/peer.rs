//! Shared ASH/EZSP peer for interleaved protocol-service tests.
use super::*;
pub(super) struct Peer {
    port: SerialStream,
    tx: u8,
    rx: u8,
}
impl Peer {
    pub(super) async fn connect(port: SerialStream) -> Result<Self> {
        Self::connect_version(port, 13).await
    }
    pub(super) async fn connect_version(mut port: SerialStream, version: u8) -> Result<Self> {
        assert_eq!(receive(&mut port).await?.control, 0xc0);
        send(&mut port, 0xc1, &[2, 0xb]).await?;
        assert_eq!(receive(&mut port).await?.control, 0x80);
        let mut p = Self { port, tx: 0, rx: 0 };
        assert_eq!(p.request().await?, [0, 0, 0, 13]);
        p.data(&[0, 0x80, 0, version, 2, 0, 0]).await?;
        if version != 13 {
            let request = p.request().await?;
            assert_eq!(&request[1..], &[0, 1, 0, 0, version]);
            p.reply(&request, 0, &[version, 2, 0, 0]).await?;
        }
        Ok(p)
    }
    pub(super) async fn request(&mut self) -> Result<Vec<u8>> {
        let f = receive(&mut self.port).await?;
        assert_eq!(f.control >> 4, self.rx);
        self.rx = (self.rx + 1) & 7;
        Ok(f.data)
    }
    pub(super) async fn data(&mut self, body: &[u8]) -> Result<()> {
        send(&mut self.port, self.tx << 4 | self.rx, body).await?;
        self.tx = (self.tx + 1) & 7;
        assert_eq!(receive(&mut self.port).await?.control & !8, 0x80 | self.tx);
        Ok(())
    }
    pub(super) async fn reply(&mut self, request: &[u8], id: u8, body: &[u8]) -> Result<()> {
        assert_eq!(&request[1..5], &[0, 1, id, 0]);
        let mut raw = vec![request[0], 0x80, 1, id, 0];
        raw.extend(body);
        self.data(&raw).await
    }
}

impl Peer {
    pub(super) async fn incoming_authenticated(
        &mut self,
        node: u16,
        ieee: u64,
        cluster: u16,
        body: &[u8],
    ) -> Result<()> {
        let mut raw = vec![0, 0x90, 1, 0x45, 0];
        let mut header = [0; 31];
        header[1..3].copy_from_slice(&0x104u16.to_le_bytes());
        header[3..5].copy_from_slice(&cluster.to_le_bytes());
        header[5..7].copy_from_slice(&[1, 1]);
        header[7..9].copy_from_slice(&0x0400u16.to_le_bytes());
        header[12..14].copy_from_slice(&node.to_le_bytes());
        header[14..22].copy_from_slice(&ieee.to_le_bytes());
        header[30] = body.len().try_into()?;
        raw.extend(header);
        raw.extend(body);
        self.data(&raw).await
    }
    pub(super) async fn incoming_on(
        &mut self,
        node: u16,
        cluster: u16,
        kind: u8,
        dst: u8,
        options: u8,
        body: &[u8],
    ) -> Result<()> {
        let mut raw = vec![0, 0x90, 1, 0x45, 0];
        let mut aps = [0u8; 19];
        aps[0] = kind;
        aps[1..3].copy_from_slice(&0x104u16.to_le_bytes());
        aps[3..5].copy_from_slice(&cluster.to_le_bytes());
        aps[5] = 1;
        aps[6] = dst;
        aps[7] = options;
        aps[14..16].copy_from_slice(&node.to_le_bytes());
        aps[18] = body.len().try_into()?;
        raw.extend(aps);
        raw.extend(body);
        self.data(&raw).await
    }
    pub(super) async fn resolve(&mut self, ieee: u64, node: u16) -> Result<()> {
        let request = self.request().await?;
        assert_eq!(&request[5..], &node.to_le_bytes());
        let mut bytes = vec![0];
        bytes.extend(ieee.to_le_bytes());
        self.reply(&request, 0x61, &bytes).await?;
        let request = self.request().await?;
        assert_eq!(&request[5..], &ieee.to_le_bytes());
        self.reply(&request, 0x60, &node.to_le_bytes()).await
    }
}
