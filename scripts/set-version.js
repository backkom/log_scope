#!/usr/bin/env node

/**
 * Synchronize SemVer version across package.json, src-tauri/tauri.conf.json,
 * src-tauri/Cargo.toml ([package]), src-tauri/Cargo.lock, and optional Windows WiX template.
 *
 * Usage: node scripts/set-version.js <semver>
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

const PROJECT_ROOT = path.join(__dirname, '..');
const PACKAGE_JSON_PATH = path.join(PROJECT_ROOT, 'package.json');
const TAURI_CONFIG_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'tauri.conf.json');
const CARGO_TOML_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'Cargo.toml');
const CARGO_LOCK_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'Cargo.lock');
const WIX_TEMPLATE_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'wix', 'main-template.wxs');

const CARGO_LOCK_PATTERN = /(\[\[package\]\]\r?\nname = "log_scope"\r?\nversion = ")([^"]+)(")/;

function assertVersion(version) {
    if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
        throw new Error(`Invalid version "${version}". Expected SemVer like 0.1.2.`);
    }
}

function detectIndent(rawText) {
    const match = rawText.match(/^[ \t]+(?=")/m);
    return match ? match[0] : '  ';
}

function updateJsonVersion(filePath, version) {
    const raw = fs.readFileSync(filePath, 'utf8');
    const indent = detectIndent(raw);
    const json = JSON.parse(raw);
    json.version = version;
    fs.writeFileSync(filePath, `${JSON.stringify(json, null, indent)}\n`);
}

function updateCargoPackageVersion(version) {
    const cargoToml = fs.readFileSync(CARGO_TOML_PATH, 'utf8');
    const packageHeaderMatch = cargoToml.match(/^\[package\][ \t]*\r?$/m);
    if (!packageHeaderMatch) {
        throw new Error('Could not find [package] section in src-tauri/Cargo.toml');
    }

    const sectionStart = packageHeaderMatch.index + packageHeaderMatch[0].length;
    const rest = cargoToml.slice(sectionStart);
    const nextSectionMatch = rest.match(/\r?\n\[[^\]]+\]/);
    const sectionEnd = nextSectionMatch ? sectionStart + nextSectionMatch.index : cargoToml.length;

    const packageBody = cargoToml.slice(sectionStart, sectionEnd);
    const versionRegex = /^version\s*=\s*"[^"]*"/m;
    if (!versionRegex.test(packageBody)) {
        throw new Error('Could not find version = "..." inside [package] section of src-tauri/Cargo.toml');
    }

    const nextPackageBody = packageBody.replace(versionRegex, `version = "${version}"`);
    fs.writeFileSync(
        CARGO_TOML_PATH,
        `${cargoToml.slice(0, sectionStart)}${nextPackageBody}${cargoToml.slice(sectionEnd)}`
    );
}

function updateCargoLockVersion(version) {
    const cargoLock = fs.readFileSync(CARGO_LOCK_PATH, 'utf8');
    if (!CARGO_LOCK_PATTERN.test(cargoLock)) {
        throw new Error('Could not find log_scope package version in src-tauri/Cargo.lock');
    }
    fs.writeFileSync(
        CARGO_LOCK_PATH,
        cargoLock.replace(CARGO_LOCK_PATTERN, `$1${version}$3`)
    );
}

function updateWixVersion(version) {
    const wixTemplate = fs.readFileSync(WIX_TEMPLATE_PATH, 'utf8');
    const nextWixTemplate = wixTemplate.replace(/Version="[^"]+"/, `Version="${version}"`);
    fs.writeFileSync(WIX_TEMPLATE_PATH, nextWixTemplate);
}

function main() {
    const version = process.argv[2];
    if (!version) {
        console.log('Usage: node scripts/set-version.js <semver>');
        process.exit(1);
    }

    assertVersion(version);

    const updated = [];
    if (fs.existsSync(TAURI_CONFIG_PATH)) {
        updateJsonVersion(TAURI_CONFIG_PATH, version);
        updated.push('src-tauri/tauri.conf.json');
    }
    if (fs.existsSync(PACKAGE_JSON_PATH)) {
        updateJsonVersion(PACKAGE_JSON_PATH, version);
        updated.push('package.json');
    }
    if (fs.existsSync(CARGO_TOML_PATH)) {
        updateCargoPackageVersion(version);
        updated.push('src-tauri/Cargo.toml');
    }
    if (fs.existsSync(CARGO_LOCK_PATH)) {
        updateCargoLockVersion(version);
        updated.push('src-tauri/Cargo.lock');
    }
    if (fs.existsSync(WIX_TEMPLATE_PATH)) {
        updateWixVersion(version);
        updated.push('src-tauri/wix/main-template.wxs');
    }

    console.log(`Set project version to ${version}`);
    console.log('Updated:');
    updated.forEach((item) => console.log(`  - ${item}`));
}

main();
