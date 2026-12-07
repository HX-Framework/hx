/**
 * Flip a PE executable's subsystem from CONSOLE to GUI, in place.
 *
 * Why this exists: hx ships two Windows binaries from one source — `hx.exe`
 * (console, because the CLI needs somewhere to print) and `hx-svc.exe`
 * (windowless, so the scheduled task does not park a console window on the
 * desktop at every logon and every supervision tick).
 *
 * Both come from one build: the release workflow copies the console hx.exe and
 * sets the subsystem byte on the copy with this script (install-from-source.ps1
 * does the same in PowerShell), so the two programs are the same bytes apart
 * from that field. A patched binary was
 * verified on Windows 11 running as the scheduled task, with no console window
 * and its logs intact.
 *
 * Signing, when it lands, happens after this in the pipeline, so the signature
 * covers the patched bytes and stays valid.
 *
 * Layout (PE/COFF): offset 0x3C holds e_lfanew → the PE signature. The Optional
 * Header starts 24 bytes later, and its Subsystem field sits at +0x44 within it
 * — so PE + 0x5C. 2 = WINDOWS_GUI, 3 = WINDOWS_CUI.
 */
import { readFileSync, writeFileSync } from "node:fs";

const CONSOLE = 3;
const GUI = 2;

/** Patch `buf` in place. Exported for the test; throws rather than guessing. */
export function setGuiSubsystem(buf: Buffer): boolean {
  if (buf.readUInt16LE(0) !== 0x5a4d) throw new Error("not a PE image (no MZ)");
  const pe = buf.readUInt32LE(0x3c);
  if (buf.readUInt32LE(pe) !== 0x00004550) throw new Error("not a PE image (no PE\\0\\0)");
  const at = pe + 0x5c;
  const cur = buf.readUInt16LE(at);
  if (cur === GUI) return false; // already windowless — idempotent
  if (cur !== CONSOLE) throw new Error(`unexpected subsystem ${cur}; refusing to patch`);
  buf.writeUInt16LE(GUI, at);
  return true;
}

// Only act when run as a command; importing this for tests must not patch
// whatever happens to be in argv.
if (import.meta.main) {
  const target = process.argv[2];
  if (!target) {
    console.error("usage: pe-subsystem.mjs <file.exe>");
    process.exit(1);
  }
  const buf = readFileSync(target);
  const changed = setGuiSubsystem(buf);
  if (changed) writeFileSync(target, buf);
  console.log(`${target}: subsystem ${changed ? "CONSOLE -> GUI (windowless)" : "already GUI"}`);
}
