//! Install generated auth modules and optional Blade assets.

use crate::templates::*;
use crate::{BreezeError, BreezeResult, ClientFrontend, InstallOptions};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tokio::{fs, io::AsyncWriteExt};

pub struct BreezeInstaller {
    base_path: PathBuf,
}

impl BreezeInstaller {
    pub fn new<P: AsRef<Path>>(base_path: P) -> BreezeResult<Self> {
        Ok(Self {
            base_path: base_path.as_ref().to_path_buf(),
        })
    }

    pub async fn install_all(&self, options: &InstallOptions) -> BreezeResult<()> {
        self.install_views(options).await?;
        self.install_controllers(options).await?;
        self.install_routes(options).await?;
        self.install_middleware(options).await
    }

    /// Install the optional Vite source, npm lock and production mount module.
    pub async fn install_frontend(&self, options: &InstallOptions) -> BreezeResult<()> {
        self.install_files(
            options,
            &[
                (
                    "package.json",
                    include_str!("templates/frontend/package.json.in"),
                ),
                (
                    "package-lock.json",
                    include_str!("templates/frontend/package-lock.json.in"),
                ),
                (
                    "vite.config.mjs",
                    include_str!("templates/frontend/vite.config.mjs.in"),
                ),
                (
                    "resources/breeze/app.js",
                    include_str!("templates/frontend/app.js.in"),
                ),
                (
                    "resources/breeze/app.css",
                    include_str!("templates/frontend/app.css.in"),
                ),
                (
                    "src/breeze_frontend.rs",
                    include_str!("templates/frontend/breeze_frontend.rs.in"),
                ),
            ],
        )
        .await
    }

    pub async fn install_client_frontend(
        &self,
        options: &InstallOptions,
        frontend: ClientFrontend,
    ) -> BreezeResult<()> {
        let (entry, package, lock, vite, client, component, ssr) = match frontend {
            ClientFrontend::React => (
                "resources/breeze/app.jsx",
                include_str!("templates/react/package.json.in"),
                include_str!("templates/react/package-lock.json.in"),
                include_str!("templates/react/vite.config.mjs.in"),
                include_str!("templates/react/app.jsx.in"),
                Some((
                    "resources/breeze/AccountPage.jsx",
                    include_str!("templates/react/AccountPage.jsx.in"),
                )),
                include_str!("templates/react/ssr.js.in"),
            ),
            ClientFrontend::Vue => (
                "resources/breeze/app.js",
                include_str!("templates/vue/package.json.in"),
                include_str!("templates/vue/package-lock.json.in"),
                include_str!("templates/vue/vite.config.mjs.in"),
                include_str!("templates/vue/app.js.in"),
                Some((
                    "resources/breeze/AccountPage.vue",
                    include_str!("templates/vue/AccountPage.vue.in"),
                )),
                include_str!("templates/vue/ssr.js.in"),
            ),
            ClientFrontend::Svelte => (
                "resources/breeze/app.js",
                include_str!("templates/svelte/package.json.in"),
                include_str!("templates/svelte/package-lock.json.in"),
                include_str!("templates/svelte/vite.config.mjs.in"),
                include_str!("templates/svelte/app.js.in"),
                Some((
                    "resources/breeze/AccountPage.svelte",
                    include_str!("templates/svelte/AccountPage.svelte.in"),
                )),
                include_str!("templates/svelte/ssr.js.in"),
            ),
        };
        let mount =
            include_str!("templates/frontend/breeze_client.rs.in").replace("__ENTRY__", entry);
        let mut files = vec![
            ("package.json", package),
            ("package-lock.json", lock),
            ("vite.config.mjs", vite),
            (entry, client),
            (
                "resources/breeze/app.css",
                include_str!("templates/frontend/app.css.in"),
            ),
            (
                "resources/breeze/profile.js",
                include_str!("templates/frontend/profile.js.in"),
            ),
            ("src/breeze_client.rs", mount.as_str()),
            ("resources/breeze/ssr.js", ssr),
            (
                "resources/breeze/ssr-server.mjs",
                include_str!("templates/frontend/ssr-server.mjs.in"),
            ),
        ];
        files.extend(component);
        self.install_files(options, &files).await
    }

    pub async fn install_views(&self, options: &InstallOptions) -> BreezeResult<()> {
        let mut files = vec![
            ("resources/views/layouts/app.blade.html", LAYOUT_APP),
            (
                "resources/views/auth/login.blade.html",
                if options.with_password_reset {
                    LOGIN_VIEW
                } else {
                    LOGIN_WITHOUT_RESET
                },
            ),
            ("resources/views/auth/register.blade.html", REGISTER_VIEW),
            ("resources/views/dashboard.blade.html", DASHBOARD_VIEW),
        ];
        if options.with_password_reset {
            files.extend([
                (
                    "resources/views/auth/forgot-password.blade.html",
                    FORGOT_PASSWORD_VIEW,
                ),
                (
                    "resources/views/auth/reset-password.blade.html",
                    RESET_PASSWORD_VIEW,
                ),
            ]);
        }
        if options.with_email_verification {
            files.push((
                "resources/views/auth/verify-email.blade.html",
                VERIFY_EMAIL_VIEW,
            ));
        }
        self.install_files(options, &files).await
    }

    pub async fn install_controllers(&self, options: &InstallOptions) -> BreezeResult<()> {
        let mut modules = String::from("pub mod login;\npub mod register;\n");
        let mut files = vec![
            ("src/controllers/auth/login.rs", LOGIN_CONTROLLER),
            ("src/controllers/auth/register.rs", REGISTER_CONTROLLER),
            ("src/controllers/dashboard.rs", DASHBOARD_CONTROLLER),
        ];
        if options.with_password_reset {
            files.push((
                "src/controllers/auth/password_reset.rs",
                PASSWORD_RESET_CONTROLLER,
            ));
            modules.push_str("pub mod password_reset;\n");
        }
        if options.with_email_verification {
            files.push((
                "src/controllers/auth/email_verification.rs",
                EMAIL_VERIFICATION_CONTROLLER,
            ));
            modules.push_str("pub mod email_verification;\n");
        }
        files.push(("src/controllers/auth/mod.rs", &modules));
        self.install_files(options, &files).await
    }

    pub async fn install_routes(&self, options: &InstallOptions) -> BreezeResult<()> {
        let routes = match (options.with_password_reset, options.with_email_verification) {
            (false, false) => AUTH_ROUTES,
            (true, false) => AUTH_ROUTES_WITH_PASSWORD_RESET,
            (false, true) => AUTH_ROUTES_WITH_EMAIL_VERIFICATION,
            (true, true) => AUTH_ROUTES_FULL,
        };
        let mut files = vec![("src/routes/auth.rs", routes)];
        if options.with_api {
            files.push(("src/routes/api.rs", API_AUTH_ROUTES));
        }
        self.install_files(options, &files).await
    }

    pub async fn install_middleware(&self, options: &InstallOptions) -> BreezeResult<()> {
        self.install_files(
            options,
            &[
                ("src/middleware/auth.rs", AUTH_MIDDLEWARE),
                ("src/middleware/guest.rs", GUEST_MIDDLEWARE),
                ("src/middleware/role.rs", ROLE_MIDDLEWARE),
                ("src/middleware/verified.rs", VERIFIED_MIDDLEWARE),
                (
                    "src/middleware/mod.rs",
                    "pub mod auth;\npub mod guest;\npub mod role;\npub mod verified;\n",
                ),
            ],
        )
        .await
    }

    async fn install_files(
        &self,
        options: &InstallOptions,
        files: &[(&str, &str)],
    ) -> BreezeResult<()> {
        let base = options.output_dir.as_deref().unwrap_or(&self.base_path);
        fs::create_dir_all(base).await?;
        for (relative, content) in files {
            let relative = Path::new(relative);
            let mut folder = base.to_path_buf();
            for component in relative.parent().unwrap().components() {
                folder.push(component);
                match fs::create_dir(&folder).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        if !fs::symlink_metadata(&folder).await?.is_dir() {
                            return Err(BreezeError::InvalidPath(folder.display().to_string()));
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let path = base.join(relative);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
            {
                Ok(mut file) => {
                    file.write_all(content.as_bytes()).await?;
                    file.flush().await?;
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    if !fs::symlink_metadata(&path).await?.is_file()
                        || fs::read(&path).await? != content.as_bytes()
                    {
                        return Err(BreezeError::InstallationError(format!(
                            "Existing file preserved: {}",
                            path.display()
                        )));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_installer_creation() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        assert_eq!(installer.base_path, temp.path());
    }

    #[tokio::test]
    async fn test_install_views() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();

        installer.install_views(&options).await.unwrap();

        assert!(temp
            .path()
            .join("resources/views/layouts/app.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("resources/views/auth/login.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("resources/views/auth/register.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("resources/views/dashboard.blade.html")
            .exists());
    }

    #[tokio::test]
    async fn test_install_controllers() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();

        installer.install_controllers(&options).await.unwrap();

        assert!(temp.path().join("src/controllers/auth/login.rs").exists());
        assert!(temp
            .path()
            .join("src/controllers/auth/register.rs")
            .exists());
        assert!(temp.path().join("src/controllers/auth/mod.rs").exists());
        assert!(temp.path().join("src/controllers/dashboard.rs").exists());
    }

    #[tokio::test]
    async fn test_install_routes() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();

        installer.install_routes(&options).await.unwrap();

        assert!(temp.path().join("src/routes/auth.rs").exists());
    }

    #[tokio::test]
    async fn test_install_middleware() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();

        installer.install_middleware(&options).await.unwrap();

        assert!(temp.path().join("src/middleware/auth.rs").exists());
        assert!(temp.path().join("src/middleware/guest.rs").exists());
        assert!(temp.path().join("src/middleware/role.rs").exists());
        assert!(temp.path().join("src/middleware/mod.rs").exists());
    }

    #[tokio::test]
    async fn test_install_all() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();

        installer.install_all(&options).await.unwrap();

        // Check views
        assert!(temp
            .path()
            .join("resources/views/auth/login.blade.html")
            .exists());

        // Check controllers
        assert!(temp.path().join("src/controllers/auth/login.rs").exists());

        // Check routes
        assert!(temp.path().join("src/routes/auth.rs").exists());

        // Check middleware
        assert!(temp.path().join("src/middleware/auth.rs").exists());
    }

    #[tokio::test]
    async fn test_install_with_password_reset() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions {
            with_password_reset: true,
            ..Default::default()
        };

        installer.install_all(&options).await.unwrap();

        assert!(temp
            .path()
            .join("resources/views/auth/forgot-password.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("resources/views/auth/reset-password.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("src/controllers/auth/password_reset.rs")
            .exists());
    }

    #[tokio::test]
    async fn test_install_with_email_verification() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions {
            with_email_verification: true,
            ..Default::default()
        };

        installer.install_all(&options).await.unwrap();

        assert!(temp
            .path()
            .join("resources/views/auth/verify-email.blade.html")
            .exists());
        assert!(temp
            .path()
            .join("src/controllers/auth/email_verification.rs")
            .exists());
        assert!(temp.path().join("src/middleware/verified.rs").exists());
    }

    #[tokio::test]
    async fn test_install_with_api() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions {
            with_api: true,
            ..Default::default()
        };

        installer.install_all(&options).await.unwrap();

        assert!(temp.path().join("src/routes/api.rs").exists());
    }
    #[tokio::test]
    async fn existing_files_are_preserved_and_identical_reinstalls_work() {
        let temp = TempDir::new().unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        let options = InstallOptions::default();
        installer.install_all(&options).await.unwrap();
        installer.install_all(&options).await.unwrap();

        let route = temp.path().join("src/routes/auth.rs");
        fs::write(&route, "// application-owned auth route")
            .await
            .unwrap();
        assert!(installer.install_routes(&options).await.is_err());
        assert_eq!(
            fs::read_to_string(route).await.unwrap(),
            "// application-owned auth route"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generated_subdirectories_cannot_follow_symlinks_outside_the_project() {
        let temp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("src")).unwrap();
        let installer = BreezeInstaller::new(temp.path()).unwrap();
        assert!(installer
            .install_routes(&InstallOptions::default())
            .await
            .is_err());
        assert!(!outside.path().join("routes").exists());
    }
}
