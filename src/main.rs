use anyhow::Result;
use clap::{Parser, Subcommand};

use distill::{
    audit, doctor, init, marketplace_manifest, plugin_manifest, run_claude, statusline, Scope,
};

#[derive(Parser, Debug)]
#[command(name = "distill")]
#[command(about = "Claude Code cost-optimization orchestrator")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Detect tools, settings, likely conflicts, and a recommended stack.
    Doctor,
    /// Initialize Claude Code settings for the selected scope.
    Init {
        #[arg(long, value_enum, default_value_t = Scope::Local)]
        scope: Scope,
        #[arg(long)]
        force: bool,
    },
    /// Print the bundled plugin manifest.
    PrintPlugin,
    /// Print the bundled marketplace manifest.
    PrintMarketplace,
    /// Run Claude in a lean token-saving profile for the current project.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Audit current project for token optimization opportunities (zero precision loss).
    Audit,
    /// Minimal built-in statusline fallback.
    Statusline,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Doctor => {
            println!("{}", serde_json::to_string_pretty(&doctor()?)?);
            Ok(())
        }
        Command::Init { scope, force } => {
            let report = init(scope, force)?;
            println!(
                "Initialized Claude Code settings at {}",
                report.target.display()
            );
            println!("Wrote companion notes at {}", report.notes_path.display());
            if let Some(path) = report.backup_path {
                println!("Backed up previous settings to {}", path.display());
            }
            if let Some(path) = report.gitignore_path {
                println!("Checked local artifact ignore rules in {}", path.display());
            }
            if let Some(path) = report.claudeignore_path {
                println!("Created .claudeignore at {}", path.display());
            }
            if let Some(path) = report.bash_hook_path {
                println!("Created Bash output cap hook at {}", path.display());
            }
            if !report.applied_notes.is_empty() {
                println!("Applied:");
                for note in report.applied_notes {
                    println!("  - {}", note);
                }
            }
            println!("Next steps:");
            for (index, step) in report.next_steps.iter().enumerate() {
                println!("  {}. {}", index + 1, step);
            }
            Ok(())
        }
        Command::PrintPlugin => {
            println!("{}", plugin_manifest());
            Ok(())
        }
        Command::PrintMarketplace => {
            println!("{}", marketplace_manifest());
            Ok(())
        }
        Command::Run { args } => std::process::exit(run_claude(&args)?),
        Command::Audit => {
            println!("{}", serde_json::to_string_pretty(&audit()?)?);
            Ok(())
        }
        Command::Statusline => {
            println!("{}", statusline());
            Ok(())
        }
    }
}
