#!/usr/bin/env node

/**
 * Sync updater endpoints, bundle flags, and Cargo package version
 * from scripts/updater.config.json and src-tauri/tauri.conf.json.
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

const PROJECT_ROOT = path.join(__dirname, '..');
const TAURI_CONFIG_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'tauri.conf.json');
const CARGO_TOML_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'Cargo.toml');
const UPDATER_CONFIG_PATH = path.join(__dirname, 'updater.config.json');

function normalizeUrlPath(...parts) {
    return parts
        .map((part, index) => {
            const value = String(part);
            if (index === 0) return value.replace(/\/+$/, '');
            return value.replace(/^\/+|\/+$/g, '');
        })
        .filter(Boolean)
        .join('/');
}

function readJson(filePath) {
    return JSON.parse(fs.readFileSync(filePath, 'utf8'));
}

function detectIndent(rawText) {
    const match = rawText.match(/^[ \t]+(?=")/m);
    return match ? match[0] : '  ';
}

function readUpdaterConfig() {
    if (!fs.existsSync(UPDATER_CONFIG_PATH)) {
        throw new Error(`Missing updater config: ${UPDATER_CONFIG_PATH}`);
    }
    const config = readJson(UPDATER_CONFIG_PATH);
    const downloadBaseUrl = process.env.DESKTOP_UPDATER_BASE_URL || config.downloadBaseUrl;
    if (!downloadBaseUrl) {
        throw new Error(`Missing downloadBaseUrl in ${UPDATER_CONFIG_PATH} (or DESKTOP_UPDATER_BASE_URL env).`);
    }
    return {
        ...config,
        downloadBaseUrl,
    };
}

/**
 * Replace only the version field inside the [package] section of Cargo.toml
 * so dependency version lines are never modified.
 */
function updateCargoPackageVersion(cargoToml, version) {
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
    return `${cargoToml.slice(0, sectionStart)}${nextPackageBody}${cargoToml.slice(sectionEnd)}`;
}

function main() {
    const updaterConfig = readUpdaterConfig();
    const endpoint = normalizeUrlPath(updaterConfig.downloadBaseUrl, '{{target}}', 'latest.json');

    if (!fs.existsSync(TAURI_CONFIG_PATH)) {
        throw new Error(`Missing Tauri config: ${TAURI_CONFIG_PATH}`);
    }

    const rawTauriConfig = fs.readFileSync(TAURI_CONFIG_PATH, 'utf8');
    const indent = detectIndent(rawTauriConfig);
    const tauriConfig = JSON.parse(rawTauriConfig);
    const version = tauriConfig.version;

    tauriConfig.bundle = tauriConfig.bundle || {};
    tauriConfig.bundle.active = true;
    tauriConfig.bundle.createUpdaterArtifacts = true;

    tauriConfig.plugins = tauriConfig.plugins || {};
    tauriConfig.plugins.updater = tauriConfig.plugins.updater || {};
    tauriConfig.plugins.updater.endpoints = [endpoint];

    const nextRawTauriConfig = `${JSON.stringify(tauriConfig, null, indent)}\n`;
    if (nextRawTauriConfig !== rawTauriConfig) {
        fs.writeFileSync(TAURI_CONFIG_PATH, nextRawTauriConfig);
        console.log(`Updated src-tauri/tauri.conf.json updater endpoint: ${endpoint}`);
    } else {
        console.log(`Tauri updater endpoint already configured: ${endpoint}`);
    }

    if (version && fs.existsSync(CARGO_TOML_PATH)) {
        const cargoToml = fs.readFileSync(CARGO_TOML_PATH, 'utf8');
        const nextCargoToml = updateCargoPackageVersion(cargoToml, version);
        if (nextCargoToml !== cargoToml) {
            fs.writeFileSync(CARGO_TOML_PATH, nextCargoToml);
            console.log(`Synced src-tauri/Cargo.toml [package] version to ${version}`);
        }
    }
}

main();
