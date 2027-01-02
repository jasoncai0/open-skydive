use anyhow::{anyhow, Result};
use clap::Parser;
use skydive_server::{
    provider::{GeminiProvider, MockProvider, OpenAiCompatProvider, VisionProvider},
    sampler::SamplerConfig,
    serve, AppState,
};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tracing::info;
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

    #[arg(long, env = "SKYDIVE_MODEL", default_value = "gemini-3.5-flash-lite")]
    model: String,

    /// Global 截图宽度（游戏文字密集场景建议 1280）
    #[arg(long, default_value_t = 768)]
    global_width: u32,

    /// 相邻两次 VLM 推理的最小冷却间隔（ms，游戏自动战斗防抖建议 2500）
    #[arg(long, default_value_t = 0)]
    min_turn_interval_ms: u64,

    /// 可选：自定义 System Prompt 文件（例如 prompts/the_bazaar.txt）
    #[arg(long)]
    prompt_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let args = Args::parse();
    let custom_prompt = if let Some(path) = &args.prompt_file {
        let content = std::fs::read_to_string(path)?;
        info!("Loaded custom system prompt from {:?} ({} bytes)", path, content.len());
        Some(content)
    } else {
        None
    };

    let provider: Arc<dyn VisionProvider> = match args.provider.as_str() {
        "mock" => Arc::new(MockProvider::default()),
        "openai_compat" => {
            if args.api_key.is_empty() {
                return Err(anyhow!(
                    "SKYDIVE_API_KEY is required when provider=openai_compat"
                ));
            }
            Arc::new(
                OpenAiCompatProvider::new(args.api_base, args.api_key, args.model)
                    .with_system_prompt(custom_prompt),
            )
        }
        "gemini" => {
            if args.api_key.is_empty() {
                return Err(anyhow!(
                    "SKYDIVE_API_KEY is required when provider=gemini"
                ));
            }
            Arc::new(
                GeminiProvider::new(args.api_key, args.model).with_system_prompt(custom_prompt),
            )
        }
        other => return Err(anyhow!("unsupported provider: {other}")),
    };

    let sampler_cfg = SamplerConfig {
        global_width: args.global_width,
        min_turn_interval_ms: args.min_turn_interval_ms,
        ..SamplerConfig::default()
    };

    let state = AppState::new(provider, sampler_cfg);
    serve(args.listen, state).await
}
