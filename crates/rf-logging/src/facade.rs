//! Laravel-style Log facade for RustForge

/// The Log facade providing a static API for logging.
///
/// # Examples
///
/// ```rust
/// use rf_logging::Log;
///
/// Log::info("User logged in");
/// Log::error("Database connection failed");
/// Log::warning("Disk space running low");
/// ```
pub struct Log;

impl Log {
    fn write(level: crate::Severity, message: &str) {
        if Self::log(level, message).is_err() {
            tracing::error!("could not write to the application log channel");
        }
    }

    pub fn info(message: &str) {
        Self::write(crate::Severity::Info, message);
    }

    pub fn error(message: &str) {
        Self::write(crate::Severity::Error, message);
    }

    pub fn warning(message: &str) {
        Self::write(crate::Severity::Warning, message);
    }

    pub fn debug(message: &str) {
        Self::write(crate::Severity::Debug, message);
    }

    pub fn emergency(message: &str) {
        Self::write(crate::Severity::Emergency, message);
    }

    pub fn alert(message: &str) {
        Self::write(crate::Severity::Alert, message);
    }

    pub fn critical(message: &str) {
        Self::write(crate::Severity::Critical, message);
    }

    pub fn notice(message: &str) {
        Self::write(crate::Severity::Notice, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_methods() {
        // These tests just verify the methods compile and run
        Log::info("Test info message");
        Log::error("Test error message");
        Log::warning("Test warning message");
        Log::debug("Test debug message");
        Log::emergency("Test emergency message");
        Log::alert("Test alert message");
        Log::critical("Test critical message");
        Log::notice("Test notice message");
    }
}
