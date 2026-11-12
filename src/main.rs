use std::num::NonZeroUsize;
use std::path::Path;

treat::modules!();

pub struct AppState;

#[treat::treat(AppState)]
pub struct App;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    // Before Treat's release packaging, the local launcher supplies the verified artifact.
    let path = std::env::var("TREAT_TEST_BUN_ARTIFACT")?;
    let fingerprint = std::env::var("TREAT_TEST_BUN_BUILD_FINGERPRINT")?.parse()?;
    // SAFETY: setup copies the trusted checkout's published artifact and its fingerprint.
    let artifact = unsafe { treat::Artifact::load(Path::new(&path), fingerprint) }?;
    let (router, app) = App::builder(AppState)
        .artifact(artifact)
        .workers(NonZeroUsize::MIN)
        .start()
        .await?;
    let listener = treat::bind("127.0.0.1:3000").await?;
    treat::serve(listener, router, app).await?;
    Ok(())
}
