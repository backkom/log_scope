#!/usr/bin/env node

/**
 * Generate Tauri v2 updater manifests and atomically upload desktop artifacts
 * (including macOS DMG / Windows installers) to a self-hosted server via SSH.
 *
 * Usage:
 *   node scripts/publish-desktop.js manifest
 *   node scripts/publish-desktop.js upload
 */

import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { execFileSync, execSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

const PROJECT_ROOT = path.join(__dirname, '..');
const UPDATER_CONFIG_PATH = path.join(__dirname, 'updater.config.json');
const TAURI_CONFIG_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'tauri.conf.json');
const UPDATER_BUILD_INFO_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'target', 'updater-build-info.json');
const DEFAULT_BUNDLE_DIR = path.join(PROJECT_ROOT, 'src-tauri', 'target', 'release', 'bundle');
const MACOS_UNIVERSAL_BUNDLE_DIR = path.join(
    PROJECT_ROOT,
    'src-tauri',
    'target',
    'universal-apple-darwin',
    'release',
    'bundle'
);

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

function escapeRegExp(value) {
    return String(value).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function shellQuote(value) {
    return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

function remoteLoginShellCommand(command) {
    return `bash -lc ${shellQuote(command)}`;
}

function ensureDir(dir) {
    if (!fs.existsSync(dir)) {
        fs.mkdirSync(dir, { recursive: true });
    }
}

function readUpdaterConfig() {
    if (!fs.existsSync(UPDATER_CONFIG_PATH)) {
        throw new Error(`Missing updater config: ${UPDATER_CONFIG_PATH}`);
    }
    const config = JSON.parse(fs.readFileSync(UPDATER_CONFIG_PATH, 'utf8'));
    const appSlug = config.appSlug;
    const downloadBaseUrl = process.env.DESKTOP_UPDATER_BASE_URL || config.downloadBaseUrl;
    const remoteUploadDir = process.env.DESKTOP_UPDATER_REMOTE_DIR || config.remoteUploadDir;

    if (!appSlug) {
        throw new Error(`Missing appSlug in ${UPDATER_CONFIG_PATH}`);
    }
    if (!downloadBaseUrl) {
        throw new Error(`Missing downloadBaseUrl in ${UPDATER_CONFIG_PATH}`);
    }
    if (!remoteUploadDir) {
        throw new Error(`Missing remoteUploadDir in ${UPDATER_CONFIG_PATH}`);
    }

    return {
        appSlug,
        downloadBaseUrl,
        remoteUploadDir,
        ssh: {
            lanSubnetPrefix: config.ssh?.lanSubnetPrefix || '192.168.50.',
            lanAlias: config.ssh?.lanAlias || 'toolkit',
            remoteAlias: config.ssh?.remoteAlias || 'toolkit_remote',
        },
        macos: {
            universal: config.macos?.universal !== false,
        },
    };
}

function readTauriConfig() {
    if (!fs.existsSync(TAURI_CONFIG_PATH)) {
        throw new Error(`Missing Tauri config: ${TAURI_CONFIG_PATH}`);
    }
    return JSON.parse(fs.readFileSync(TAURI_CONFIG_PATH, 'utf8'));
}

function readUpdaterBuildInfo() {
    if (!fs.existsSync(UPDATER_BUILD_INFO_PATH)) {
        return {};
    }
    try {
        return JSON.parse(fs.readFileSync(UPDATER_BUILD_INFO_PATH, 'utf8'));
    } catch (err) {
        console.warn(`Warning: Failed to read ${UPDATER_BUILD_INFO_PATH}: ${err.message}`);
        return {};
    }
}

function resolveBundleDir(buildInfo) {
    if (buildInfo.bundle_dir && fs.existsSync(buildInfo.bundle_dir)) {
        return buildInfo.bundle_dir;
    }
    if (os.platform() === 'darwin' && fs.existsSync(MACOS_UNIVERSAL_BUNDLE_DIR)) {
        return MACOS_UNIVERSAL_BUNDLE_DIR;
    }
    return DEFAULT_BUNDLE_DIR;
}

function getCurrentUpdaterTarget() {
    const platform = os.platform();
    if (platform === 'darwin') {
        return 'darwin';
    }
    if (platform === 'win32') {
        return 'windows';
    }
    throw new Error(`Unsupported updater platform: ${platform}`);
}

function getCurrentUpdaterArch() {
    return os.arch() === 'arm64' ? 'aarch64' : 'x86_64';
}

function getArtifactArch(filePath) {
    const normalized = filePath.replace(/\\/g, '/');
    const fileName = path.basename(filePath).toLowerCase();
    const archSource = `${normalized} ${fileName}`;

    if (/(universal|universal-apple-darwin)/i.test(archSource)) {
        return 'universal';
    }
    if (/(aarch64|arm64)/i.test(archSource)) {
        return 'aarch64';
    }
    if (/(x64|x86_64|amd64)/i.test(archSource)) {
        return 'x86_64';
    }
    return getCurrentUpdaterArch();
}

function getArtifactExtension(filePath) {
    const fileName = path.basename(filePath).toLowerCase();
    for (const extension of ['.app.tar.gz', '.msi.zip', '.nsis.zip', '.tar.gz']) {
        if (fileName.endsWith(extension)) {
            return extension;
        }
    }
    return path.extname(filePath);
}

function getPublishedFileName(appSlug, filePath) {
    const extension = getArtifactExtension(filePath);
    const platform = getCurrentUpdaterTarget();
    const arch = getArtifactArch(filePath);
    return `${appSlug}_${platform}_${arch}${extension}`;
}

function getUpdaterPlatformKeysForArtifact(artifactPath) {
    const target = getCurrentUpdaterTarget();
    const arch = getArtifactArch(artifactPath);
    if (target === 'darwin' && arch === 'universal') {
        return ['darwin-aarch64', 'darwin-x86_64'];
    }
    return [`${target}-${arch}`];
}

function detectUpdaterPlatform(filePath) {
    const fileName = path.basename(filePath).toLowerCase();
    const parentDir = path.basename(path.dirname(filePath)).toLowerCase();
    const arch = getArtifactArch(filePath);

    if (parentDir === 'macos' || fileName.endsWith('.app.tar.gz')) {
        return `darwin-${arch}`;
    }
    if (
        parentDir === 'msi' ||
        parentDir === 'nsis' ||
        fileName.endsWith('.msi') ||
        fileName.endsWith('.msi.zip') ||
        fileName.endsWith('-setup.exe') ||
        fileName.endsWith('-setup.nsis.zip')
    ) {
        return `windows-${arch}`;
    }
    return null;
}

function findFiles(dir, extensions) {
    if (!fs.existsSync(dir)) {
        return [];
    }
    return fs
        .readdirSync(dir)
        .filter((file) => extensions.some((ext) => file.endsWith(ext)))
        .map((file) => path.join(dir, file));
}

function findFilesRecursive(dir, extensions, excludeDir, maxDepth = 8, currentDepth = 0) {
    if (!fs.existsSync(dir) || currentDepth > maxDepth) {
        return [];
    }
    const resolvedExclude = excludeDir ? `${path.resolve(excludeDir)}${path.sep}` : null;
    let results = [];
    for (const item of fs.readdirSync(dir, { withFileTypes: true })) {
        const fullPath = path.join(dir, item.name);
        if (resolvedExclude && path.resolve(fullPath).startsWith(resolvedExclude)) {
            continue;
        }
        if (item.isDirectory()) {
            results = results.concat(findFilesRecursive(fullPath, extensions, excludeDir, maxDepth, currentDepth + 1));
        } else if (item.isFile() && extensions.some((ext) => item.name.endsWith(ext))) {
            results.push(fullPath);
        }
    }
    return results;
}

function newestFile(files) {
    if (files.length === 0) {
        return null;
    }
    return files
        .map((file) => ({ file, mtimeMs: fs.statSync(file).mtimeMs }))
        .sort((a, b) => b.mtimeMs - a.mtimeMs)[0].file;
}

function isArtifactForVersion(filePath, version) {
    const fileName = path.basename(filePath);
    const versionPattern = new RegExp(`(^|[_-])${escapeRegExp(version)}([_-]|\\.|$)`, 'i');
    return versionPattern.test(fileName);
}

function findCurrentUpdaterArtifact(bundleDir, version) {
    const target = getCurrentUpdaterTarget();
    const platformKey = `${target}-${getCurrentUpdaterArch()}`;
    const universalPlatformKey = `${target}-universal`;
    const updaterPublishDir = path.join(bundleDir, 'updater');

    const candidates = findFilesRecursive(
        bundleDir,
        ['.app.tar.gz', '.tar.gz', '.msi.zip', '.msi', '.nsis.zip', '.exe'],
        updaterPublishDir
    )
        .filter((file) => fs.existsSync(`${file}.sig`))
        .filter((file) => {
            const detected = detectUpdaterPlatform(file);
            return detected === platformKey || detected === universalPlatformKey;
        })
        .sort((a, b) => fs.statSync(b).mtimeMs - fs.statSync(a).mtimeMs);

    const versionUniversal = candidates.find(
        (file) => detectUpdaterPlatform(file) === universalPlatformKey && isArtifactForVersion(file, version)
    );
    if (versionUniversal) return versionUniversal;

    const versionArch = candidates.find((file) => isArtifactForVersion(file, version));
    if (versionArch) return versionArch;

    const anyUniversal = candidates.find((file) => detectUpdaterPlatform(file) === universalPlatformKey);
    if (anyUniversal) return anyUniversal;

    return candidates[0] || null;
}

function findCurrentPlatformInstaller(bundleDir) {
    const target = getCurrentUpdaterTarget();
    if (target === 'darwin') {
        return newestFile(findFiles(path.join(bundleDir, 'dmg'), ['.dmg']));
    }
    const nsisExe = newestFile(findFiles(path.join(bundleDir, 'nsis'), ['.exe']));
    if (nsisExe) {
        return nsisExe;
    }
    return newestFile(findFiles(path.join(bundleDir, 'msi'), ['.msi']));
}

function copyFileAs(src, destDir, fileName) {
    const destPath = path.join(destDir, fileName);
    if (path.resolve(src) === path.resolve(destPath)) {
        return;
    }
    const exists = fs.existsSync(destPath);
    console.log(`  Copying: ${path.basename(src)} -> ${fileName}${exists ? ' (overwriting)' : ''}`);
    fs.copyFileSync(src, destPath);
}

function removeStalePublishedArtifacts(publishDir, keepNames) {
    if (!fs.existsSync(publishDir)) {
        return;
    }
    const keepSet = new Set(keepNames.map((name) => path.resolve(path.join(publishDir, name))));
    const removableExtensions = new Set(['.dmg', '.msi', '.exe', '.sig', '.zip', '.gz']);

    for (const item of fs.readdirSync(publishDir, { withFileTypes: true })) {
        if (!item.isFile()) {
            continue;
        }
        const fullPath = path.join(publishDir, item.name);
        if (keepSet.has(path.resolve(fullPath))) {
            continue;
        }
        if (!removableExtensions.has(path.extname(item.name).toLowerCase())) {
            continue;
        }
        fs.unlinkSync(fullPath);
        console.log(`  Removed stale file: ${item.name}`);
    }
}

function getUpdaterPublishDir(bundleDir) {
    return path.join(bundleDir, 'updater', getCurrentUpdaterTarget());
}

function generateManifest() {
    console.log('\nGenerating Tauri updater manifest...\n');

    const updaterConfig = readUpdaterConfig();
    const tauriConfig = readTauriConfig();
    const version = tauriConfig.version;
    if (!version) {
        throw new Error(`Missing version in ${TAURI_CONFIG_PATH}`);
    }

    const buildInfo = readUpdaterBuildInfo();
    const bundleDir = resolveBundleDir(buildInfo);
    const target = getCurrentUpdaterTarget();
    const productName = tauriConfig.productName || updaterConfig.appSlug;
    const notes = process.env.DESKTOP_UPDATER_NOTES || `${productName} ${version}`;
    const pubDate = process.env.DESKTOP_UPDATER_PUB_DATE || buildInfo.pub_date || new Date().toISOString();

    if (!process.env.DESKTOP_UPDATER_PUB_DATE && !buildInfo.pub_date) {
        console.warn('Warning: updater-build-info.json not found; falling back to current timestamp for pub_date.');
        console.warn('Always run tauri:build before publish:manifest so binary build time matches latest.json.');
    }

    const artifactPath = findCurrentUpdaterArtifact(bundleDir, version);
    if (!artifactPath) {
        throw new Error(
            `No signed updater artifact found in ${bundleDir} for ${target}. ` +
            'Run tauri:build with TAURI_SIGNING_PRIVATE_KEY and bundle.createUpdaterArtifacts=true.'
        );
    }

    const installerPath = findCurrentPlatformInstaller(bundleDir);
    if (target === 'darwin' && !installerPath) {
        throw new Error(
            `No .dmg installer found in ${path.join(bundleDir, 'dmg')}. ` +
            'Ensure bundle.targets in src-tauri/tauri.conf.json includes "dmg".'
        );
    }

    const publishDir = getUpdaterPublishDir(bundleDir);
    ensureDir(publishDir);

    const artifactName = getPublishedFileName(updaterConfig.appSlug, artifactPath);
    const sigName = `${artifactName}.sig`;
    const keepNames = ['latest.json', artifactName, sigName];

    let installerName = null;
    if (installerPath) {
        installerName = getPublishedFileName(updaterConfig.appSlug, installerPath);
        if (!keepNames.includes(installerName)) {
            keepNames.push(installerName);
        }
    }

    removeStalePublishedArtifacts(publishDir, keepNames);

    copyFileAs(artifactPath, publishDir, artifactName);
    copyFileAs(`${artifactPath}.sig`, publishDir, sigName);
    if (installerPath && installerName && installerName !== artifactName) {
        copyFileAs(installerPath, publishDir, installerName);
    } else if (!installerPath) {
        console.warn(`Warning: No ${target} installer found to copy beside updater files.`);
    }

    const signature = fs.readFileSync(path.join(publishDir, sigName), 'utf8').trim();
    const artifactUrl = normalizeUrlPath(updaterConfig.downloadBaseUrl, target, artifactName);
    const platforms = {};
    for (const platformKey of getUpdaterPlatformKeysForArtifact(artifactPath)) {
        platforms[platformKey] = {
            signature,
            url: artifactUrl,
        };
    }

    const manifest = {
        version,
        notes,
        pub_date: pubDate,
        platforms,
    };

    const manifestPath = path.join(publishDir, 'latest.json');
    fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);

    console.log(`\n  Bundle dir: ${bundleDir}`);
    console.log(`  Wrote: ${manifestPath}`);
    console.log(`  pub_date: ${pubDate}`);
    console.log(`  Artifact URL: ${artifactUrl}`);
    if (installerName) {
        console.log(`  Installer: ${installerName}`);
    }
    console.log('  Platforms:');
    Object.keys(platforms).sort().forEach((key) => console.log(`   - ${key}`));
    console.log('\nUpdater manifest generated successfully.');
}

function getLocalIPv4() {
    if (os.platform() !== 'darwin') {
        return null;
    }
    for (const iface of ['en0', 'en1']) {
        try {
            const ip = execSync(`ipconfig getifaddr ${iface}`, {
                encoding: 'utf8',
                stdio: ['ignore', 'pipe', 'ignore'],
            }).trim();
            if (ip) {
                return ip;
            }
        } catch (err) {
            // Try next interface.
        }
    }
    return null;
}

function selectSshAlias(sshConfig) {
    if (process.env.DESKTOP_UPDATER_SSH_ALIAS) {
        return { localIp: null, alias: process.env.DESKTOP_UPDATER_SSH_ALIAS, source: 'env' };
    }
    const localIp = getLocalIPv4();
    const isLan = Boolean(localIp && localIp.startsWith(sshConfig.lanSubnetPrefix));
    return {
        localIp,
        alias: isLan ? sshConfig.lanAlias : sshConfig.remoteAlias,
        source: isLan ? `lan(${sshConfig.lanSubnetPrefix}*)` : 'remote-default',
    };
}

function listFilesForUpload(localDir) {
    if (!fs.existsSync(localDir)) {
        return { artifactFiles: [], manifestPath: null, installerFile: null };
    }
    const manifestPath = path.join(localDir, 'latest.json');
    if (!fs.existsSync(manifestPath)) {
        return { artifactFiles: [], manifestPath: null, installerFile: null };
    }

    const artifactFiles = fs
        .readdirSync(localDir, { withFileTypes: true })
        .filter((entry) => entry.isFile() && entry.name !== 'latest.json' && !entry.name.startsWith('.'))
        .map((entry) => entry.name)
        .sort();

    const installerFile = artifactFiles.find((name) => /\.(dmg|exe|msi)$/i.test(name)) || null;
    return { artifactFiles, manifestPath, installerFile };
}

function createRemoteInstallerCleanupScript(remoteDir) {
    return `
const fs = require('fs');
const path = require('path');
const remoteDir = ${JSON.stringify(remoteDir)};
const keepVersions = 5;
const installerPattern = /\\.(dmg|exe|msi)$/i;
const versionPattern = /(\\d+\\.\\d+\\.\\d+(?:[-+][0-9A-Za-z.-]+)?)/;

function parseVersion(version) {
  const [main, suffix = ''] = version.split(/[-+]/, 2);
  return {
    raw: version,
    parts: main.split('.').map((part) => Number(part)),
    suffix,
  };
}

function compareVersionsDesc(a, b) {
  const va = parseVersion(a);
  const vb = parseVersion(b);
  for (let index = 0; index < 3; index += 1) {
    const diff = (vb.parts[index] || 0) - (va.parts[index] || 0);
    if (diff !== 0) return diff;
  }
  if (!va.suffix && vb.suffix) return -1;
  if (va.suffix && !vb.suffix) return 1;
  return vb.suffix.localeCompare(va.suffix);
}

const files = fs.existsSync(remoteDir)
  ? fs.readdirSync(remoteDir).filter((file) => installerPattern.test(file))
  : [];
const byVersion = new Map();
for (const file of files) {
  const match = file.match(versionPattern);
  if (!match) continue;
  const version = match[1];
  if (!byVersion.has(version)) byVersion.set(version, []);
  byVersion.get(version).push(file);
}

const versionsToDelete = Array.from(byVersion.keys())
  .sort(compareVersionsDesc)
  .slice(keepVersions);
const deleted = [];
for (const version of versionsToDelete) {
  for (const file of byVersion.get(version)) {
    fs.unlinkSync(path.join(remoteDir, file));
    deleted.push(file);
  }
}

if (deleted.length > 0) {
  console.log('Deleted old versioned installer files:');
  deleted.forEach((file) => console.log(' - ' + file));
}
`;
}

function uploadFiles() {
    console.log('\nUploading desktop updater and installer files...\n');

    const updaterConfig = readUpdaterConfig();
    const buildInfo = readUpdaterBuildInfo();
    const bundleDir = resolveBundleDir(buildInfo);
    const target = getCurrentUpdaterTarget();
    const localDir = getUpdaterPublishDir(bundleDir);
    const remoteDir = normalizeUrlPath(updaterConfig.remoteUploadDir, target);
    const { localIp, alias, source } = selectSshAlias(updaterConfig.ssh);
    const { artifactFiles, manifestPath, installerFile } = listFilesForUpload(localDir);

    if (!manifestPath || artifactFiles.length === 0) {
        throw new Error(
            `Missing latest.json or artifact files in ${localDir}. Run publish:manifest first.`
        );
    }

    const tmpPrefix = `.upload-tmp-${process.pid}-${Date.now()}-`;
    let uploadStarted = false;
    let uploadCommitted = false;

    console.log(`  Local IP: ${localIp || 'not detected'}`);
    console.log(`  SSH alias: ${alias} (${source})`);
    console.log(`  Local directory: ${localDir}`);
    console.log(`  Remote directory: ${remoteDir}`);
    console.log(`  Files: ${artifactFiles.join(', ')}, latest.json`);

    try {
        execFileSync('ssh', [alias, remoteLoginShellCommand(`mkdir -p -- ${shellQuote(remoteDir)}`)], {
            stdio: 'inherit',
        });

        uploadStarted = true;

        // Upload staged artifact files first so latest.json never references incomplete uploads.
        for (const file of artifactFiles) {
            console.log(`  Uploading ${file}...`);
            execFileSync('scp', [`./${file}`, `${alias}:${remoteDir}/${tmpPrefix}${file}`], {
                cwd: localDir,
                stdio: 'inherit',
            });
        }

        console.log('  Uploading latest.json...');
        execFileSync('scp', ['./latest.json', `${alias}:${remoteDir}/${tmpPrefix}latest.json`], {
            cwd: localDir,
            stdio: 'inherit',
        });

        // Atomically swap staged artifacts first, and latest.json last.
        const moveCommands = [
            'set -euo pipefail',
            `remote_dir=${shellQuote(remoteDir)}`,
            `prefix=${shellQuote(tmpPrefix)}`,
            `cleanup_tmp() { rm -f -- "$remote_dir/$prefix"*; }`,
            'trap cleanup_tmp ERR',
            ...artifactFiles.map((file) => {
                const qFile = shellQuote(file);
                return `mv -f -- "$remote_dir/$prefix"${qFile} "$remote_dir/"${qFile}`;
            }),
            `mv -f -- "$remote_dir/$prefix"latest.json "$remote_dir/"latest.json`,
        ].join('; ');

        execFileSync('ssh', [alias, remoteLoginShellCommand(moveCommands)], {
            stdio: 'inherit',
        });
        uploadCommitted = true;

        // Optional cleanup of legacy versioned installers (never touches fixed-name files).
        if (process.env.DESKTOP_UPDATER_SKIP_CLEANUP !== '1') {
            try {
                const cleanupScriptBase64 = Buffer.from(
                    createRemoteInstallerCleanupScript(remoteDir),
                    'utf8'
                ).toString('base64');
                execFileSync(
                    'ssh',
                    [
                        alias,
                        remoteLoginShellCommand(
                            `if command -v node >/dev/null 2>&1; then node -e "$(printf %s ${shellQuote(cleanupScriptBase64)} | base64 -d)"; fi`
                        ),
                    ],
                    { stdio: 'inherit' }
                );
            } catch (cleanupErr) {
                console.warn(`Warning: Optional remote cleanup failed: ${cleanupErr.message}`);
            }
        }
    } finally {
        if (uploadStarted && !uploadCommitted) {
            try {
                execFileSync(
                    'ssh',
                    [alias, remoteLoginShellCommand(`rm -f -- ${shellQuote(remoteDir)}/${shellQuote(tmpPrefix)}*`)],
                    { stdio: 'ignore' }
                );
            } catch (cleanupErr) {
                // Ignore cleanup failure after upload error.
            }
        }
    }

    console.log('\nUpload completed successfully.');
    console.log(`  Manifest URL: ${normalizeUrlPath(updaterConfig.downloadBaseUrl, target, 'latest.json')}`);
    if (installerFile) {
        console.log(`  Installer URL: ${normalizeUrlPath(updaterConfig.downloadBaseUrl, target, installerFile)}`);
    }
}

function main() {
    const command = (process.argv[2] || '').toLowerCase();
    if (command === 'manifest') {
        generateManifest();
        return;
    }
    if (command === 'upload') {
        uploadFiles();
        return;
    }
    console.log('Usage: node scripts/publish-desktop.js <manifest|upload>');
    process.exit(command ? 1 : 0);
}

main();
