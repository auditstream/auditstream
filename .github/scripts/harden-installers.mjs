// Makes the npm package and the PowerShell installer that dist generates check the SHA-256 of the
// archive they download. dist 0.34.0 only does so in the shell installer and the Homebrew formula.
// Also adds a test block to the Homebrew formula, which dist 0.34.0 leaves out: `brew test` and
// the CI of auditstream/homebrew-tap run it.
//
// Usage: node harden-installers.mjs <distrib directory> <dist-manifest.json>
//
// Every edit must match exactly, so a new version of dist that changes its templates stops the
// build (release-builds.yml runs this before the tag) instead of shipping an installer without the
// check.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [distrib, manifestPath] = process.argv.slice(2);
if (distrib === undefined || manifestPath === undefined) {
  throw new Error("usage: harden-installers.mjs <distrib directory> <dist-manifest.json>");
}
// GNU tar of the ubuntu runner, by path so that PATH cannot replace it.
const TAR = "/usr/bin/tar";
const NPM_TARBALL = "auditstream-npm-package.tar.gz";
const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");

/** SHA-256 of an archive of this release, which must match its manifest entry. */
function archiveSha256(name) {
  const actual = sha256(join(distrib, name));
  const recorded = manifest.artifacts[name]?.checksums?.sha256;
  if (actual !== recorded) {
    throw new Error(`${name}: SHA-256 ${actual}, the manifest says ${recorded}`);
  }
  return actual;
}

function replaceOnce(text, search, replacement, what) {
  const parts = text.split(search);
  if (parts.length !== 2) {
    throw new Error(`${what}: expected one match, found ${parts.length - 1}`);
  }
  return parts.join(replacement);
}

const unpacked = mkdtempSync(join(tmpdir(), "auditstream-npm-"));
try {
  const tarball = join(distrib, NPM_TARBALL);
  execFileSync(TAR, ["-xzf", tarball, "-C", unpacked]);

  const packageJson = join(unpacked, "package", "package.json");
  const pkg = JSON.parse(readFileSync(packageJson, "utf8"));
  const platforms = Object.values(pkg.supportedPlatforms);
  if (platforms.length === 0) {
    throw new Error("package.json has no supportedPlatforms");
  }
  for (const platform of platforms) {
    if ("sha256" in platform) {
      throw new Error("package.json has checksums already");
    }
    platform.sha256 = archiveSha256(platform.artifactName);
  }
  writeFileSync(packageJson, `${JSON.stringify(pkg, null, 2)}\n`);

  const installer = join(unpacked, "package", "binary-install.js");
  let js = readFileSync(installer, "utf8");
  js = replaceOnce(js, "  mkdtemp,\n", "  mkdtemp,\n  readFileSync,\n", "binary-install.js fs");
  js = replaceOnce(
    js,
    'const { tmpdir } = require("os");\n',
    'const { tmpdir } = require("os");\nconst { createHash } = require("crypto");\n',
    "binary-install.js crypto",
  );
  js = replaceOnce(
    js,
    '            sink.on("close", () => {\n',
    `            sink.on("close", () => {
              const actual = createHash("sha256")
                .update(readFileSync(tempFile))
                .digest("hex");
              if (actual !== this.platform.sha256) {
                rmSync(directory, { recursive: true, force: true });
                return reject(
                  new Error(
                    \`SHA-256 mismatch for \${this.filename}: expected \${this.platform.sha256}, got \${actual}\`,
                  ),
                );
              }
`,
    "binary-install.js check",
  );
  writeFileSync(installer, js);

  execFileSync(TAR, [
    "--sort=name",
    "--owner=0",
    "--group=0",
    "--numeric-owner",
    "-czf",
    tarball,
    "-C",
    unpacked,
    "package",
  ]);
} finally {
  rmSync(unpacked, { recursive: true, force: true });
}

// The tarball changed, so its recorded checksums change too.
const tarballSha256 = sha256(join(distrib, NPM_TARBALL));
const recorded = manifest.artifacts[NPM_TARBALL]?.checksums?.sha256;
if (recorded === undefined) {
  throw new Error(`the manifest has no SHA-256 for ${NPM_TARBALL}`);
}
manifest.artifacts[NPM_TARBALL].checksums.sha256 = tarballSha256;
writeFileSync(manifestPath, JSON.stringify(manifest, null, 2));
const sums = join(distrib, "sha256.sum");
writeFileSync(
  sums,
  replaceOnce(
    readFileSync(sums, "utf8"),
    `${recorded} *${NPM_TARBALL}\n`,
    `${tarballSha256} *${NPM_TARBALL}\n`,
    "sha256.sum",
  ),
);

const powershell = join(distrib, "auditstream-installer.ps1");
let ps1 = readFileSync(powershell, "utf8");
let embedded = 0;
ps1 = ps1.replace(/^( *)"artifact_name" = "([^"]+)"(\r?)$/gm, (line, indent, name, cr) => {
  embedded += 1;
  return `${line}\n${indent}"sha256" = "${archiveSha256(name)}"${cr}`;
});
const declared = ps1.split('"zip_ext" = ').length - 1;
if (embedded === 0 || embedded !== declared) {
  throw new Error(`auditstream-installer.ps1: ${embedded} checksums for ${declared} platforms`);
}
ps1 = replaceOnce(
  ps1,
  "  Invoke-DownloadFile -client $wc -url $url -path $dir_path\n",
  `  Invoke-DownloadFile -client $wc -url $url -path $dir_path

  # Check the archive before unpacking it. Uses .NET because Get-FileHash is not always available.
  $hasher = [System.Security.Cryptography.SHA256]::Create()
  $stream = [System.IO.File]::OpenRead($dir_path)
  try {
    $actual_sha256 = [System.BitConverter]::ToString($hasher.ComputeHash($stream)).Replace("-", "").ToLowerInvariant()
  } finally {
    $stream.Dispose()
    $hasher.Dispose()
  }
  if ($actual_sha256 -ne $info["sha256"]) {
    Remove-Item -Force $dir_path
    throw "ERROR: SHA-256 mismatch for \${artifact_name}: expected $($info["sha256"]), got $actual_sha256"
  }
`,
  "auditstream-installer.ps1 check",
);
writeFileSync(powershell, ps1);

// No checksum covers the formula, so it changes alone.
const formula = join(distrib, "auditstream.rb");
writeFileSync(
  formula,
  replaceOnce(
    readFileSync(formula, "utf8"),
    "    pkgshare.install(*leftover_contents) unless leftover_contents.empty?\n  end\nend\n",
    `    pkgshare.install(*leftover_contents) unless leftover_contents.empty?
  end

  test do
    assert_match "auditstream #{version}", shell_output("#{bin}/auditstream --version")
  end
end
`,
    "auditstream.rb test",
  ),
);

console.log(
  `${NPM_TARBALL}: ${tarballSha256}; auditstream-installer.ps1: ${embedded} platforms; auditstream.rb: test block`,
);
