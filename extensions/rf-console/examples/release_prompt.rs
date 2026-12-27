//! Local interactive example. Never connects to or changes a deployment.
use rf_console::{Prompts, Question};

fn main() -> Result<(), rf_console::prompts::PromptError> {
    let mut ui = Prompts::terminal();
    let name = ui.text(
        Question::new("Project name")
            .required()
            .transform(|s| s.trim().to_owned()),
    )?;
    let workers = ui.number(Question::new("Worker count").default("2"), 1..=64)?;
    let target = ui.select("Target", &["local", "staging"], Some(0))?;
    let password = ui.password(Question::new("Example password").required())?;
    drop(password);
    if ui.confirm("Show summary?", false)? {
        ui.info(&format!("project={name} workers={workers} target={target}"))?;
    }
    Ok(())
}
