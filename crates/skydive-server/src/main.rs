use anyhow::{anyhow, Result};
use clap::Parser;
use skydive_server::{
    provider::{GeminiProvider, MockProvider, OpenAiCompatProvider, VisionProvider},
    sampler::SamplerConfig,
    serve, AppState,
};
use std::{net::SocketAddr, sync::Arc};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "skydive-server", about = "Open-Skydive WebRTC + VLM Server")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,

    /// Provider: mock | openai_compat | gemini
    #[arg(long, env = "SKYDIVE_PROVIDER", default_value = "mock")]
    provider: String,

    #[arg(long, env = "SKYDIVE_API_BASE", default_value = "https://api.openai.com/v1")]
    api_base: String,

    #[arg(long, env = "SKYDIVE_API_KEY", default_value = "")]
    api_key: String,

    #[arg(long, env = "SKYDIVE_MODEL", default_value = "gpt-4o-mini")]
    model: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let args = Args::parse();
    let provider: Arc<dyn VisionProvider> = match args.provider.as_str() {
        "mock" => Arc::new(MockProvider::default()),
        "openai_compat" => {
            if args.api_key.is_empty() {
                return Err(anyhow!(
                    "SKYDIVE_API_KEY is required when provider=openai_compat"
                ));
            }
            Arc::new(OpenAiCompatProvider::new(
                args.api_base,
                args.api_key,
                args.model,
            ))
        }
        "gemini" => {
            if args.api_key.is_empty() {
                return Err(anyhow!(
                    "SKYDIVE_API_KEY is required when provider=gemini"
                ));
            }
            Arc::new(GeminiProvider::new(args.api_key, args.model))
        }
        other => return Err(anyhow!("unsupported provider: {other}")),
    };

    let state = AppState::new(provider, SamplerConfig::default());
    serve(args.listen, state).await
}
