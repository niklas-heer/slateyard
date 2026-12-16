import { cpSync, readFileSync, rmSync, writeFileSync } from "node:fs";

const file = (name) => new URL(name, import.meta.url);
const version = readFileSync(file("../Cargo.toml"), "utf8")
  .match(/^version = "(\d+\.\d+\.\d+)"$/m)?.[1];
if (!version) throw Error("Missing package version");
rmSync(file("dist"), { recursive: true, force: true });
cpSync(file("public"), file("dist"), { recursive: true });
for (const image of ["header.png", "screenshot-overview.png", "screenshot-thread.png", "screenshot-automations.png", "screenshot-stats.png"])
  cpSync(file("../assets/" + image), file("dist/" + image));
const index = file("dist/index.html");
writeFileSync(index, readFileSync(index, "utf8").replaceAll("{{version}}", version));
console.log("Built slateyard " + version + " in website/dist");
