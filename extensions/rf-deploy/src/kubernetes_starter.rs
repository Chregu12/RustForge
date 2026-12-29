use crate::{compose_starter::SQLITE_URL, DeployError, DeployResult, KubernetesBuilder};
use std::{borrow::Cow, fmt::Write};

#[derive(Clone, Copy)]
pub(super) struct Starter {
    pub api: bool,
    pub postgres: bool,
}

pub(super) fn validate_service(builder: &KubernetesBuilder) -> DeployResult<()> {
    if !dns_label(&builder.app_name)
        || !builder.app_name.as_bytes()[0].is_ascii_lowercase()
        || (builder.starter.is_some_and(|starter| starter.postgres)
            && builder.app_name.len() + "-migrate".len() > 63)
    {
        return Err(DeployError::InvalidConfig(
            "Invalid Kubernetes application name".into(),
        ));
    }
    if !dns_label(&builder.namespace) {
        return Err(DeployError::InvalidConfig(
            "Invalid Kubernetes namespace".into(),
        ));
    }
    if builder.port == 0 {
        return Err(DeployError::InvalidConfig(
            "Application port must be positive".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate(builder: &KubernetesBuilder) -> DeployResult<()> {
    validate_service(builder)?;
    let image = &builder.image;
    if image.len() > 512
        || !image
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || image.ends_with(['/', ':', '@'])
        || image.contains("//")
        || !image.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/' | b'@')
        })
    {
        return Err(DeployError::InvalidConfig(
            "Invalid Kubernetes image reference".into(),
        ));
    }
    if !probe_path(&builder.liveness_path) || !probe_path(&builder.readiness_path) {
        return Err(DeployError::InvalidConfig(
            "Invalid Kubernetes HTTP probe path".into(),
        ));
    }
    Ok(())
}

fn dns_label(value: &str) -> bool {
    let end = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    value.len() <= 63
        && value.as_bytes().first().is_some_and(end)
        && value.as_bytes().last().is_some_and(end)
        && value.bytes().all(|byte| end(&byte) || byte == b'-')
}

pub(super) fn probe_path(value: &str) -> bool {
    value.starts_with('/')
        && !value.starts_with("//")
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'/' | b'_' | b'-' | b'.' | b'~' | b'%' | b'?' | b'&' | b'=' | b':' | b'+'
                )
        })
}

pub(super) fn legacy_scalar(value: &str) -> Cow<'_, str> {
    if value.ends_with(':')
        || value.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "y" | "n" | "on" | "off" | "null"
        )
    {
        Cow::Owned(format!("\"{value}\""))
    } else {
        Cow::Borrowed(value)
    }
}

const POD_SECURITY: &str = "      automountServiceAccountToken: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        fsGroup: 10001
        seccompProfile:
          type: RuntimeDefault
";

const CONTAINER_SECURITY: &str = "        securityContext:
          allowPrivilegeEscalation: false
          capabilities:
            drop: [ALL]
";

const DATABASE_MOUNT: &str = "        volumeMounts:
        - name: database
          mountPath: /app/database
";

const POSTGRES_CA_MOUNT: &str = "        volumeMounts:
        - name: postgres-ca
          mountPath: /run/forge-postgres-ca
          readOnly: true
";

fn postgres_ca_volume(yaml: &mut String, app_name: &str) {
    // The CA is optional when the server uses a public root. SQLx will reject
    // a missing or invalid CA if the URL explicitly selects its file.
    let _ = write!(
        yaml,
        r#"      volumes:
      - name: postgres-ca
        secret:
          secretName: "{app_name}-secrets"
          optional: true
          items:
          - key: POSTGRES_CA_PEM
            path: ca.pem
"#
    );
}

pub(super) fn deployment(builder: &KubernetesBuilder, starter: Starter) -> String {
    let name = &builder.app_name;
    let namespace = &builder.namespace;
    let image = &builder.image;
    let port = builder.port;
    let liveness = &builder.liveness_path;
    let readiness = &builder.readiness_path;
    let replicas = if starter.postgres {
        builder.replicas
    } else {
        1
    };
    let mut yaml = format!(
        r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: "{name}"
  namespace: "{namespace}"
spec:
  replicas: {replicas}
"#
    );
    if !starter.postgres {
        yaml.push_str("  strategy:\n    type: Recreate\n");
    }
    yaml.push_str(&format!(
        r#"  selector:
    matchLabels:
      app: "{name}"
  template:
    metadata:
      labels:
        app: "{name}"
    spec:
{POD_SECURITY}"#
    ));

    let env = environment(builder, starter);
    if !starter.postgres {
        let env = environment(
            builder,
            Starter {
                api: false,
                ..starter
            },
        );
        yaml.push_str("      initContainers:\n");
        let _ = write!(
            yaml,
            r#"      - name: migrate
        image: "{image}"
        args: ["--forge-migrate", "run", "--force"]
{CONTAINER_SECURITY}{env}{DATABASE_MOUNT}"#
        );
    }
    let _ = write!(
        yaml,
        r#"      containers:
      - name: "{name}"
        image: "{image}"
{CONTAINER_SECURITY}{env}        ports:
        - name: http
          containerPort: {port}
        startupProbe:
          httpGet:
            path: "{liveness}"
            port: http
          periodSeconds: 2
          failureThreshold: 30
        livenessProbe:
          httpGet:
            path: "{liveness}"
            port: http
          periodSeconds: 10
          timeoutSeconds: 2
        readinessProbe:
          httpGet:
            path: "{readiness}"
            port: http
          periodSeconds: 5
          timeoutSeconds: 2
"#
    );

    if starter.postgres {
        yaml.push_str(POSTGRES_CA_MOUNT);
        postgres_ca_volume(&mut yaml, name);
    } else {
        yaml.push_str(DATABASE_MOUNT);
        let _ = write!(
            yaml,
            r#"      volumes:
      - name: database
        persistentVolumeClaim:
          claimName: "{name}-database"
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: "{name}-database"
  namespace: "{namespace}"
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 1Gi
"#
        );
    }
    yaml
}

pub(super) fn job(builder: &KubernetesBuilder, starter: Starter) -> String {
    let name = &builder.app_name;
    let namespace = &builder.namespace;
    let image = &builder.image;
    let env = environment(
        builder,
        Starter {
            api: false,
            ..starter
        },
    );
    let mut yaml = format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: "{name}-migrate"
  namespace: "{namespace}"
spec:
  backoffLimit: 1
  activeDeadlineSeconds: 600
  template:
    spec:
      restartPolicy: Never
{POD_SECURITY}      containers:
      - name: migrate
        image: "{image}"
        args: ["--forge-migrate", "run", "--force"]
{CONTAINER_SECURITY}{env}{POSTGRES_CA_MOUNT}"#
    );
    postgres_ca_volume(&mut yaml, name);
    yaml
}

fn environment(builder: &KubernetesBuilder, starter: Starter) -> String {
    let port = builder.port;
    let mut env = format!(
        r#"        env:
        - name: APP_ENV
          value: "production"
        - name: HOST
          value: "0.0.0.0"
        - name: PORT
          value: "{port}"
        - name: RUST_LOG
          value: "info"
"#
    );
    if starter.postgres {
        secret(&mut env, &builder.app_name, "DATABASE_URL");
    } else {
        let _ = writeln!(
            env,
            "        - name: DATABASE_URL\n          value: \"{SQLITE_URL}\""
        );
    }
    if starter.api {
        secret(&mut env, &builder.app_name, "JWT_SECRET");
    }
    env
}

fn secret(yaml: &mut String, app_name: &str, key: &str) {
    let _ = write!(
        yaml,
        r#"        - name: {key}
          valueFrom:
            secretKeyRef:
              name: "{app_name}-secrets"
              key: {key}
"#
    );
}
