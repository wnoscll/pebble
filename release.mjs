// New versions for everyone who has Pebble. Each Pebble looks at the newest release on GitHub (src/update.rs) and takes
// Pebble.exe from it only when update.json beside it is signed with the key in .env.
//   node release.mjs key       makes that key, once, and prints the half that belongs in src/update.rs
//   node release.mjs sign      release.ps1 calls it: dist/update.json for dist/Pebble.exe
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, sign, verify } from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const root = import.meta.dirname, env = path.join(root, ".env"), dist = path.join(root, "dist");
/** The key as the 32 bytes that src/update.rs holds. */
const half = (key) => createPublicKey(key).export({ format: "der", type: "spki" }).subarray(-32).toString("base64");

function secret() {
  if (!process.env.PEBBLE_KEY && fs.existsSync(env)) process.loadEnvFile(env);
  return process.env.PEBBLE_KEY && createPrivateKey({ format: "der", type: "pkcs8", key: Buffer.from(process.env.PEBBLE_KEY, "base64") });
}

const steps = {
  key() {
    if (secret()) throw new Error("There is a key already. With another one no Pebble would take new versions any more");
    const { privateKey } = generateKeyPairSync("ed25519");
    fs.appendFileSync(env, `PEBBLE_KEY=${privateKey.export({ format: "der", type: "pkcs8" }).toString("base64")}\n`);
    console.log(half(privateKey));
  },
  sign() {
    const key = secret();
    if (!key) throw new Error("PEBBLE_KEY is missing in .env. Without it nobody gets a new version");
    if (!fs.readFileSync(path.join(root, "src/update.rs"), "utf8").includes(half(key))) throw new Error("The key in .env is not the one in src/update.rs");
    const exe = fs.readFileSync(path.join(dist, "Pebble.exe"));
    const version = /^version = "(\d+\.\d+\.\d+)"$/m.exec(fs.readFileSync(path.join(root, "Cargo.toml"), "utf8"))[1];
    const data = JSON.stringify({ version, size: exe.length, sum: createHash("sha256").update(exe).digest("hex") });
    const signature = sign(null, Buffer.from(data), key);
    if (!verify(null, Buffer.from(data), createPublicKey(key), signature)) throw new Error("The signature is wrong");
    fs.writeFileSync(path.join(dist, "update.json"), JSON.stringify({ data, sign: signature.toString("base64") }));
    console.log(`update.json: Pebble ${version}, ${(exe.length / 1e6).toFixed(1)} MB`);
  },
};
if (!steps[process.argv[2]]) throw new Error("node release.mjs key | sign");
steps[process.argv[2]]();
