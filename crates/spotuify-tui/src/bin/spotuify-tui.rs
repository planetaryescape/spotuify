use anyhow::Result;
use spotuify_tui::app::TuiExit;

#[tokio::main]
async fn main() -> Result<()> {
    match spotuify_tui::run_tui().await? {
        TuiExit::Quit => Ok(()),
        TuiExit::RestartDaemon => {
            eprintln!("Run `spotuify daemon restart` to apply the daemon update.");
            Ok(())
        }
    }
}
