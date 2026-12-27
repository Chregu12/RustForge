#!/usr/bin/env python3
"""Check the reference application's Kubernetes manifests locally."""

import argparse
import copy
import ipaddress
import json
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

import yaml

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = {
    ("apps/v1", "Deployment"): "deployment-apps-v1.json",
    ("v1", "ConfigMap"): "configmap-v1.json",
    ("v1", "PersistentVolumeClaim"): "persistentvolumeclaim-v1.json",
    ("v1", "Secret"): "secret-v1.json",
    ("v1", "Service"): "service-v1.json",
}
SENSITIVE_FILES = {
    "JWT_SECRET_FILE": "jwt",
    "DATABASE_URL_FILE": "db-url",
    "RF_TLS_CERT_FILE": "tls.crt",
    "RF_TLS_KEY_FILE": "tls.key",
}
SECRET_FILES = set(SENSITIVE_FILES.values()) | {"app-ca.pem", "postgres-ca.pem"}
MOUNT = "/run/reference-secrets"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def load(directory):
    documents = {}
    for path in sorted(directory.glob("*.yaml")):
        for document in yaml.safe_load_all(path.read_text(encoding="utf-8")):
            if document is None:
                continue
            identity = (document["apiVersion"], document["kind"])
            require(identity not in documents, f"duplicate manifest kind {identity}")
            documents[identity] = document
    require(documents.keys() == SCHEMAS.keys(), "unexpected or missing manifest kinds")
    return documents


def check(documents):
    deployment = documents[("apps/v1", "Deployment")]["spec"]
    pod = deployment["template"]["spec"]
    app, = pod["containers"]
    service = documents[("v1", "Service")]["spec"]
    config = documents[("v1", "ConfigMap")]["data"]
    secret = documents[("v1", "Secret")]
    claim = documents[("v1", "PersistentVolumeClaim")]
    labels = deployment["template"]["metadata"]["labels"]
    require(deployment["replicas"] == 1 and deployment["strategy"]["type"] == "Recreate",
            "the shared uploads claim requires a single Recreate deployment")
    require(deployment["selector"]["matchLabels"] == service["selector"] == labels,
            "Deployment and Service selectors must match the pod")
    require(service["type"] == "ClusterIP" and service["ports"] ==
            [{"name": "https", "port": 443, "targetPort": "https"}]
            and not service.get("externalIPs") and not pod.get("hostNetwork"),
            "the Service must expose only the internal HTTPS endpoint")
    require(app["ports"] == [{"name": "https", "containerPort": 3000}]
            and config["PORT"] == "3000", "container and listener ports must agree")
    require(pod.get("automountServiceAccountToken") is False,
            "the application does not need a service account token")

    environment = {entry["name"]: entry["value"] for entry in app["env"]}
    require(environment == {name: f"{MOUNT}/{filename}"
                            for name, filename in SENSITIVE_FILES.items()},
            "TLS and credentials must use their mounted file paths")
    require(app["envFrom"] == [{"configMapRef": {
        "name": documents[("v1", "ConfigMap")]["metadata"]["name"]}}],
        "only non-secret ConfigMap values may be imported")
    require(set(config).isdisjoint({"JWT_SECRET", "DATABASE_URL", *SENSITIVE_FILES}),
            "credential inputs belong to mounted files")
    require(not secret.get("data") and not secret.get("stringData"),
            "keep Secret values out of the repository template")
    volumes = {entry["name"]: entry for entry in pod["volumes"]}
    mounts = {entry["name"]: entry for entry in app["volumeMounts"]}
    projection = volumes["reference-secrets"]["secret"]
    require(projection["secretName"] == secret["metadata"]["name"]
            and projection["defaultMode"] == 0o440
            and {entry["key"]: entry["path"] for entry in projection["items"]} ==
                {name: name for name in SECRET_FILES},
            "the secret projection must provide the exact restricted file set")
    require(mounts["reference-secrets"] ==
            {"name": "reference-secrets", "mountPath": MOUNT, "readOnly": True},
            "mount credentials read-only")
    require(volumes["uploads"]["persistentVolumeClaim"]["claimName"] == claim["metadata"]["name"]
            and mounts["uploads"]["mountPath"] == config["RF_STORAGE_ROOT"],
            "persistent uploads must cover the application storage root")
    require(pod["securityContext"]["runAsNonRoot"]
            and app["securityContext"]["readOnlyRootFilesystem"]
            and mounts["tmp"]["mountPath"] == "/tmp",
            "retain a non-root read-only container with writable temporary storage")
    for probe, endpoint in (("startupProbe", "live"), ("livenessProbe", "live"),
                            ("readinessProbe", "ready")):
        spec = app[probe]
        require(spec["exec"]["command"] == [
            "rf-transport", "get", "--ca", f"{MOUNT}/app-ca.pem",
            "--peer", "127.0.0.1:3000", "--path", f"/health/{endpoint}",
        ], f"{probe} must call the verified {endpoint} HTTPS endpoint")
        require(spec["timeoutSeconds"] > 7, f"{probe} must allow the TLS client's timeout")


def check_schemas(documents, directory):
    import jsonschema
    from referencing import Registry

    for identity, document in documents.items():
        schema = json.loads((directory / SCHEMAS[identity]).read_text(encoding="utf-8"))
        validator = jsonschema.Draft7Validator
        validator(schema, registry=Registry()).validate(document)


def check_database_url(value):
    message = "DATABASE_URL_FILE must contain a PostgreSQL URL with verify-full and the projected CA"
    value = value.removesuffix("\n").removesuffix("\r")
    require(not any(char.isspace() for char in value), message)
    try:
        url = urlsplit(value)
        query = parse_qsl(url.query, keep_blank_values=True, strict_parsing=True)
        host = url.hostname
        external = bool(host) and host.rstrip(".").lower() != "localhost"
        if external:
            try:
                external = not ipaddress.ip_address(host).is_loopback
            except ValueError:
                pass  # A DNS name is valid for an external endpoint.
        valid = (url.scheme in {"postgres", "postgresql"} and external
                 and url.username and url.password and url.path.strip("/") and not url.fragment
                 and url.port != 0)
        require(valid, message)
    except ValueError:
        raise ValueError(message) from None
    options = dict(query)
    require(len(query) == len(options)
            and options.get("sslmode") == "verify-full"
            and options.get("sslrootcert") == f"{MOUNT}/postgres-ca.pem"
            and options.keys() <= {"sslmode", "sslrootcert", "application_name"}, message)


def check_regressions(documents):
    for change in (
        lambda app: app["readinessProbe"]["exec"]["command"].append("--status"),
        lambda app: app["env"].append({"name": "DATABASE_URL", "value": "unsafe"}),
        lambda app: app["volumeMounts"][-1].update(readOnly=False),
    ):
        broken = copy.deepcopy(documents)
        app = broken[("apps/v1", "Deployment")]["spec"]["template"]["spec"]["containers"][0]
        change(app)
        try:
            check(broken)
        except ValueError:
            continue
        raise RuntimeError("an insecure manifest fixture was accepted")
    check_database_url("postgres://fixture:fixture@db.example.invalid/app"
                       "?sslmode=verify-full&sslrootcert=/run/reference-secrets/postgres-ca.pem")
    for query in ("sslmode=prefer", "sslmode=verify-full&sslmode=disable",
                  "sslmode=verify-full&sslrootcert=/other.pem"):
        try:
            check_database_url(f"postgres://fixture:fixture@db.example.invalid/app?{query}")
        except ValueError:
            continue
        raise RuntimeError("an insecure database URL fixture was accepted")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--schema-dir", type=Path, required=True,
                        help="directory of local Kubernetes standalone strict JSON schemas")
    parser.add_argument("--database-url-file", type=Path,
                        help="also check an operator-provided database URL file without printing it")
    args = parser.parse_args()
    documents = load(ROOT / "examples/reference-app/k8s")
    check_schemas(documents, args.schema_dir)
    check(documents)
    check_regressions(documents)
    if args.database_url_file:
        check_database_url(args.database_url_file.read_text(encoding="utf-8"))
    print("Reference Kubernetes manifests passed offline schema and transport checks")


if __name__ == "__main__":
    main()
