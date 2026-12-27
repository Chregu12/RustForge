//! Screenshot functionality

use crate::{DuskError, DuskResult};
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// Screenshot configuration
#[derive(Debug, Clone)]
pub struct ScreenshotConfig {
    pub directory: PathBuf,
    pub format: ScreenshotFormat,
    pub full_page: bool,
}

impl Default for ScreenshotConfig {
    fn default() -> Self {
        Self {
            directory: PathBuf::from("tests/Browser/screenshots"),
            format: ScreenshotFormat::Png,
            full_page: false,
        }
    }
}

/// Screenshot format
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotFormat {
    Png,
    Jpeg,
}

/// Screenshot helper
pub struct Screenshot {
    pub data: Vec<u8>,
    pub name: String,
    pub path: PathBuf,
}

impl Screenshot {
    /// Create a new screenshot
    pub fn new(data: Vec<u8>, name: impl Into<String>, path: PathBuf) -> Self {
        Self {
            data,
            name: name.into(),
            path,
        }
    }

    /// Save screenshot to file
    pub fn save(&self) -> DuskResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.path, &self.data)?;
        Ok(())
    }

    /// Compare with a baseline screenshot
    pub fn compare_with_baseline(&self, baseline_path: &Path) -> DuskResult<ScreenshotComparison> {
        let baseline_data = match std::fs::read(baseline_path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ScreenshotComparison::NoBaseline)
            }
            Err(error) => return Err(error.into()),
        };
        let actual = image_pixels(&self.data)?;
        let baseline = image_pixels(&baseline_data)?;
        if actual.dimensions() != baseline.dimensions() {
            return Ok(ScreenshotComparison::Different {
                difference_percent: 100.0,
            });
        }
        let changed = actual
            .pixels()
            .zip(baseline.pixels())
            .filter(|(left, right)| left != right)
            .count();
        if changed == 0 {
            return Ok(ScreenshotComparison::Match);
        }
        let pixels = f64::from(actual.width()) * f64::from(actual.height());
        Ok(ScreenshotComparison::Different {
            difference_percent: changed as f64 * 100.0 / pixels,
        })
    }

    /// Update the baseline with this screenshot
    pub fn update_baseline(&self, baseline_path: &Path) -> DuskResult<()> {
        if let Some(parent) = baseline_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(baseline_path, &self.data)?;
        Ok(())
    }
}

/// Screenshot comparison result
#[derive(Debug)]
pub enum ScreenshotComparison {
    /// Screenshots match
    Match,
    /// Screenshots are different
    Different { difference_percent: f64 },
    /// No baseline exists
    NoBaseline,
}

impl ScreenshotComparison {
    /// Check if screenshots match within tolerance
    pub fn matches_within(&self, tolerance: f64) -> bool {
        match self {
            ScreenshotComparison::Match => true,
            ScreenshotComparison::Different { difference_percent } => {
                *difference_percent <= tolerance
            }
            ScreenshotComparison::NoBaseline => false,
        }
    }
}

fn image_pixels(bytes: &[u8]) -> DuskResult<image::RgbaImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map(|image| image.to_rgba8())
        .map_err(|_| DuskError::ScreenshotError("Could not decode screenshot".into()))
}

/// Screenshot assertion macros
#[macro_export]
macro_rules! assert_screenshot {
    ($browser:expr, $name:expr) => {{
        let screenshot = $browser.screenshot($name).await?;
        let screenshot = $crate::Screenshot::new(
            screenshot,
            $name,
            std::path::PathBuf::from(format!("tests/Browser/screenshots/{}.png", $name)),
        );

        let baseline = std::path::PathBuf::from(format!("tests/Browser/baselines/{}.png", $name));
        let comparison = screenshot.compare_with_baseline(&baseline)?;

        match comparison {
            $crate::screenshot::ScreenshotComparison::NoBaseline => {
                screenshot.update_baseline(&baseline)?;
                tracing::warn!("Created baseline screenshot for {}", $name);
            }
            $crate::screenshot::ScreenshotComparison::Different { difference_percent } => {
                screenshot.save()?;
                return Err($crate::DuskError::AssertionFailed(format!(
                    "Screenshot '{}' differs from baseline by {:.2}%",
                    $name, difference_percent
                )));
            }
            $crate::screenshot::ScreenshotComparison::Match => {}
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(color: [u8; 4]) -> Vec<u8> {
        let mut image = image::RgbaImage::new(2, 1);
        image.put_pixel(0, 0, image::Rgba(color));
        let mut output = Cursor::new(Vec::new());
        image
            .write_to(&mut output, image::ImageFormat::Png)
            .unwrap();
        output.into_inner()
    }

    #[test]
    fn screenshot_tolerance_measures_changed_pixels() {
        let directory = tempfile::tempdir().unwrap();
        let baseline = directory.path().join("baseline.png");
        std::fs::write(&baseline, png([1, 2, 3, 255])).unwrap();
        let current = Screenshot::new(png([0, 0, 0, 255]), "fixture", baseline.clone());
        let comparison = current.compare_with_baseline(&baseline).unwrap();
        assert!(comparison.matches_within(50.0));
        assert!(!comparison.matches_within(49.9));
    }
}
