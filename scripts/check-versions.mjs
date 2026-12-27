import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

/** @param {string} relative */
const read = (relative) => readFileSync(path.join(root, relative), "utf8");

/**
 * @param {string} text
 * @param {RegExp} pattern
 * @param {string} label
 */
function requiredMatch(text, pattern, label) {
  const match = text.match(pattern);
  if (!match) {
    throw new Error(`无法从 ${label} 读取版本号`);
  }
  return match[1];
}

const packageJson = JSON.parse(read("package.json"));
const expected = packageJson.version;
if (typeof expected !== "string" || expected.length === 0) {
  throw new Error("package.json 缺少 version");
}

const packageLock = JSON.parse(read("package-lock.json"));
const cargoToml = read("src-tauri/Cargo.toml");
const cargoLock = read("src-tauri/Cargo.lock");
const tauriConfig = JSON.parse(read("src-tauri/tauri.conf.json"));
const readme = read("README.md");

const cargoLockBlock = cargoLock
  .split(/\r?\n\[\[package\]\]\r?\n/)
  .find((block) => /^name = "agents-dashboard"$/m.test(block));
const cargoLockVersion = cargoLockBlock
  ? requiredMatch(cargoLockBlock, /^version = "([^"]+)"$/m, "src-tauri/Cargo.lock")
  : null;

const versions = [
  ["package.json", expected],
  ["package-lock.json (root)", packageLock.version],
  ["package-lock.json (packages[\"\"])", packageLock.packages?.[""]?.version],
  ["src-tauri/Cargo.toml", requiredMatch(cargoToml, /^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m, "src-tauri/Cargo.toml")],
  ["src-tauri/Cargo.lock", cargoLockVersion],
  ["src-tauri/tauri.conf.json", tauriConfig.version],
  ["README.md 版本徽章", requiredMatch(readme, /version-([0-9]+\.[0-9]+\.[0-9]+)-/, "README.md 版本徽章")],
];

const mismatches = versions.filter(([, version]) => version !== expected);
if (mismatches.length > 0) {
  console.error(`版本号不一致（以 package.json 的 ${expected} 为准）：`);
  for (const [source, version] of mismatches) {
    console.error(`  - ${source}: ${version ?? "缺失"}`);
  }
  process.exit(1);
}

const rustChannel = requiredMatch(
  read("rust-toolchain.toml"),
  /^channel\s*=\s*"([^"]+)"/m,
  "rust-toolchain.toml",
);
/** @type {Array<[string, string[]]>} */
const workflowPins = [];
for (const source of [".github/workflows/ci.yml", ".github/workflows/release.yml"]) {
  const pins = [...read(source).matchAll(/dtolnay\/rust-toolchain@([0-9][0-9.]*)/g)].map(
    (match) => match[1] ?? "",
  );
  if (pins.length === 0) {
    throw new Error(`无法从 ${source} 读取 Rust 工具链版本`);
  }
  workflowPins.push([source, pins]);
}
const rustMismatches = workflowPins.flatMap(([source, pins]) =>
  pins.filter((pin) => pin !== rustChannel).map((pin) => `${source}: ${pin}（应为 ${rustChannel}）`),
);
if (rustMismatches.length > 0) {
  console.error(`Rust 工具链版本不一致（以 rust-toolchain.toml 的 ${rustChannel} 为准）：`);
  for (const mismatch of rustMismatches) {
    console.error(`  - ${mismatch}`);
  }
  process.exit(1);
}

console.log(`版本一致：${expected}（${versions.length} 处）；Rust 工具链一致：${rustChannel}`);
