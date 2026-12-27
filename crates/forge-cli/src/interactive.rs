#![allow(dead_code)] // utility helpers reserved for CLI commands, not all consumed yet
//! Interactive prompts for the CLI
//!
//! This module provides rich, user-friendly interactive prompts for generating
//! code scaffolding, with smart defaults and validation.

use anyhow::Result;
use console::style;
use rf_console::{Prompts, Question};

/// Configuration for creating a new model
#[derive(Debug, Clone)]
pub struct ModelConfig {
    pub name: String,
    pub create_migration: bool,
    pub create_factory: bool,
    pub create_seeder: bool,
    pub add_timestamps: bool,
    pub add_soft_deletes: bool,
}

/// Configuration for creating a new controller
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    pub name: String,
    pub controller_type: ControllerType,
    pub create_routes: bool,
    pub add_to_resource_routes: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ControllerType {
    Resource,
    Api,
    Invokable,
    Plain,
}

impl std::fmt::Display for ControllerType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControllerType::Resource => write!(f, "Resource (CRUD)"),
            ControllerType::Api => write!(f, "API (JSON)"),
            ControllerType::Invokable => write!(f, "Invokable (Single action)"),
            ControllerType::Plain => write!(f, "Plain"),
        }
    }
}

/// Configuration for creating a migration
#[derive(Debug, Clone)]
pub struct MigrationConfig {
    pub name: String,
    pub table_name: Option<String>,
    pub migration_type: MigrationType,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MigrationType {
    Create,
    Modify,
    Drop,
    Custom,
}

impl std::fmt::Display for MigrationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MigrationType::Create => write!(f, "Create new table"),
            MigrationType::Modify => write!(f, "Modify existing table"),
            MigrationType::Drop => write!(f, "Drop table"),
            MigrationType::Custom => write!(f, "Custom migration"),
        }
    }
}

/// Print a section header with formatting
pub fn print_section_header(title: &str) {
    let border = "─".repeat(title.len() + 4);
    println!();
    println!("┌{}┐", border);
    println!("│  {}  │", style(title).bold().cyan());
    println!("└{}┘", border);
    println!();
}

/// Print a success checkmark with message
pub fn print_success(message: &str) {
    println!("{} {}", style("✓").green().bold(), message);
}

/// Print an info message
pub fn print_info(message: &str) {
    println!("{} {}", style("→").blue().bold(), message);
}

/// Print a warning message
pub fn print_warning(message: &str) {
    println!("{} {}", style("⚠").yellow().bold(), message);
}

/// Print next steps
pub fn print_next_steps(steps: &[&str]) {
    println!();
    println!("{}", style("Next steps:").bold().cyan());
    for (i, step) in steps.iter().enumerate() {
        println!("  {}. {}", i + 1, step);
    }
    println!();
}

fn identifier(label: &str, upper: bool) -> Question<'_> {
    Question::new(label)
        .required()
        .max_bytes(128)
        .transform(|s| s.trim().to_owned())
        .validate(move |s| {
            if upper && !s.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
                return Err("Start the name with an uppercase letter.".into());
            }
            crate::commands::make::validate_name(s).map_err(|e| e.to_string())
        })
}

pub fn prompt_model_config() -> Result<ModelConfig> {
    let mut ui = Prompts::terminal();
    Ok(ModelConfig {
        name: ui.text(identifier("Model name", true))?,
        create_migration: ui.confirm("Create migration?", true)?,
        create_factory: ui.confirm("Create factory?", true)?,
        create_seeder: ui.confirm("Create seeder?", false)?,
        add_timestamps: ui.confirm("Add timestamps?", true)?,
        add_soft_deletes: ui.confirm("Add soft deletes?", false)?,
    })
}

pub fn prompt_controller_config() -> Result<ControllerConfig> {
    let mut ui = Prompts::terminal();
    let name = ui.text(identifier("Controller name", true))?;
    let types = [
        ControllerType::Resource,
        ControllerType::Api,
        ControllerType::Invokable,
        ControllerType::Plain,
    ];
    let controller_type = types[ui.select("Type", &types, Some(0))?].clone();
    let create_routes = matches!(
        controller_type,
        ControllerType::Resource | ControllerType::Api
    ) && ui.confirm("Create route?", true)?;
    let add_to_resource_routes = create_routes && ui.confirm("Add to resource routes?", true)?;
    Ok(ControllerConfig {
        name,
        controller_type,
        create_routes,
        add_to_resource_routes,
    })
}

pub fn prompt_migration_config() -> Result<MigrationConfig> {
    let mut ui = Prompts::terminal();
    let types = [
        MigrationType::Create,
        MigrationType::Modify,
        MigrationType::Drop,
        MigrationType::Custom,
    ];
    let migration_type = types[ui.select("Migration type", &types, Some(0))?].clone();
    let table_name = if migration_type == MigrationType::Custom {
        None
    } else {
        Some(
            ui.text(
                Question::new("Table name (plural)")
                    .required()
                    .validate(|s| {
                        if s.bytes().any(|c| c.is_ascii_uppercase() || c == b'-') {
                            return Err("Use lowercase letters, digits and underscores.".into());
                        }
                        crate::commands::make::validate_name(s).map_err(|e| e.to_string())
                    }),
            )?,
        )
    };
    let name = match (&migration_type, table_name.as_deref()) {
        (MigrationType::Create, Some(table)) => format!("create_{table}_table"),
        (MigrationType::Drop, Some(table)) => format!("drop_{table}_table"),
        (MigrationType::Modify, Some(table)) => {
            let change = ui.text(identifier("Change (e.g. add_email)", false))?;
            format!("{change}_to_{table}")
        }
        _ => ui.text(identifier("Migration name", false))?,
    };
    Ok(MigrationConfig {
        name,
        table_name,
        migration_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_controller_type_display() {
        assert_eq!(ControllerType::Resource.to_string(), "Resource (CRUD)");
        assert_eq!(ControllerType::Api.to_string(), "API (JSON)");
        assert_eq!(
            ControllerType::Invokable.to_string(),
            "Invokable (Single action)"
        );
        assert_eq!(ControllerType::Plain.to_string(), "Plain");
    }

    #[test]
    fn test_migration_type_display() {
        assert_eq!(MigrationType::Create.to_string(), "Create new table");
        assert_eq!(MigrationType::Modify.to_string(), "Modify existing table");
        assert_eq!(MigrationType::Drop.to_string(), "Drop table");
        assert_eq!(MigrationType::Custom.to_string(), "Custom migration");
    }

    #[test]
    fn test_model_config_creation() {
        let config = ModelConfig {
            name: "User".to_string(),
            create_migration: true,
            create_factory: true,
            create_seeder: false,
            add_timestamps: true,
            add_soft_deletes: false,
        };

        assert_eq!(config.name, "User");
        assert!(config.create_migration);
        assert!(config.create_factory);
        assert!(!config.create_seeder);
        assert!(config.add_timestamps);
        assert!(!config.add_soft_deletes);
    }

    #[test]
    fn test_controller_config_creation() {
        let config = ControllerConfig {
            name: "UserController".to_string(),
            controller_type: ControllerType::Resource,
            create_routes: true,
            add_to_resource_routes: true,
        };

        assert_eq!(config.name, "UserController");
        assert_eq!(config.controller_type, ControllerType::Resource);
        assert!(config.create_routes);
        assert!(config.add_to_resource_routes);
    }

    #[test]
    fn test_migration_config_creation() {
        let config = MigrationConfig {
            name: "create_users_table".to_string(),
            table_name: Some("users".to_string()),
            migration_type: MigrationType::Create,
        };

        assert_eq!(config.name, "create_users_table");
        assert_eq!(config.table_name, Some("users".to_string()));
        assert_eq!(config.migration_type, MigrationType::Create);
    }
}
