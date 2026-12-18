// The test CA lives only for the lifetime of one test suite.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { connect } from "node:tls";
import assert from "node:assert/strict";

export function issueCertificates(dir) {
  const run = (...args) => execFileSync("openssl", args, { cwd: dir, stdio: "pipe" });
  const key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"];
  run("req", "-x509", ...key, "-days", "1", "-subj", "/CN=RTM1 test CA",
      "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", "ca.key", "-out", "ca.pem");
  function issue(name, usage) {
    run("req", "-new", ...key, "-subj", "/CN=" + name, "-keyout", name + ".key", "-out", name + ".csr");
    writeFileSync(join(dir, name + ".ext"), [
      "basicConstraints=critical,CA:FALSE", "keyUsage=critical,digitalSignature",
      "extendedKeyUsage=" + usage, "subjectAltName=DNS:" + name,
    ].join("\n"));
    run("x509", "-req", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
        "-in", name + ".csr", "-days", "1", "-extfile", name + ".ext", "-out", name + ".pem");
    return { MEDIA_TLS_CA: join(dir,"ca.pem"), MEDIA_TLS_CERT: join(dir, name + ".pem"),
      MEDIA_TLS_KEY: join(dir, name + ".key") };
  }
  return {
    engine: issue("media.test", "serverAuth"),
    gateway: { ...issue("gateway.test", "clientAuth"), MEDIA_TLS_NAME: "media.test" },
  };
}

export async function rejectAnonymous(address, ca) {
  await new Promise((resolve, reject) => {
    const stream = connect({ host: "127.0.0.1", port: Number(address.split(":")[1]),
      ca: readFileSync(ca), servername: "media.test", minVersion: "TLSv1.3" });
    stream.setTimeout(2000, () => stream.destroy(Error("missing TLS rejection")));
    stream.once("secureConnect", () => stream.write(Buffer.alloc(15)));
    stream.once("data", () => reject(Error("anonymous RTM1 client was accepted")));
    stream.once("error", error => {
      try {
        assert.match(error.message, /certificate required/i);
        resolve();
      } catch (cause) { reject(cause); }
    });
    stream.once("close", () => reject(Error("missing TLS alert")));
  });
}
