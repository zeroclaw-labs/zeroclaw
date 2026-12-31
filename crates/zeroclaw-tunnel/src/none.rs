use super::Tunnel;
use anyhow::Result;

/// No-op tunnel — direct local access, no external exposure.
pub struct NoneTunnel;

#[async_trait::async_trait]
impl Tunnel for NoneTunnel {
    fn name(&self) -> &str {
        "none"
    }

    async fn start(&self, local_host: &str, local_port: u16) -> Result<String> {
        Ok(format!("http://{local_host}:{local_port}"))
    }

    async fn stop(&self) -> Result<()> {
        Ok(())
    }

    async fn health_check(&self) -> bool {
        true
    }

    fn public_url(&self) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_access_stays_local_and_healthy_without_a_public_url() {
        let tunnel = NoneTunnel;
        assert_eq!(tunnel.name(), "none");
        assert!(tunnel.public_url().is_none());
        assert!(tunnel.health_check().await);

        let url = tunnel.start("127.0.0.1", 7788).await.unwrap();
        assert_eq!(url, "http://127.0.0.1:7788");
        assert!(tunnel.public_url().is_none());
        tunnel.stop().await.unwrap();
    }
}
