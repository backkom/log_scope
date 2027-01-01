#!/usr/bin/env node

/**
 * Build Tauri v2 desktop bundles with a unified build timestamp for
 * same-version rebuild detection and local minisign key loading.
 */

import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const require = createRequire(import.meta.url);

const PROJECT_ROOT = path.join(__dirname, '..');
const UPDATER_CONFIG_PATH = path.join(__dirname, 'updater.config.json');
const PRIVATE_KEY_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'updater-private.key');
const PRIVATE_KEY_PASSWORD_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'updater-private.key.password');
const UPDATER_BUILD_INFO_PATH = path.join(PROJECT_ROOT, 'src-tauri', 'target', 'updater-build-info.json');

const MACOS_UNIVERSAL_TARGET = 'universal-apple-darwin';
const MACOS_UNIVERSAL_RUST_TARGETS = ['aarch64-apple-darwin', 'x86_64-apple-darwin'];

function readUpdaterConfig() {
    if (!fs.existsSync(UPDATER_CONFIG_PATH)) {
        return {};
    }
    return JSON.parse(fs.readFileSync(UPDATER_CONFIG_PATH, 'utf8'));
}

function run(command, args, options = {}) {
    const result = spawnSync(command, args, {
        cwd: PROJECT_ROOT,
        stdio: 'inherit',
        ...options,
    });

    if (result.error) {
        console.error(`Failed to execute "${command}": ${result.error.message}`);
        process.exit(1);
    }
    if (result.status !== 0) {
        process.exit(result.status || 1);
    }
}

function parseExplicitTarget(args) {
    for (let i = 0; i < args.length; i += 1) {
        const arg = args[i];
        if (arg === '--target' && args[i + 1]) {
            return args[i + 1];
        }
        if (arg.startsWith('--target=')) {
            return arg.slice('--target='.length);
        }
    }
    return null;
}

function getBuildArgs(argv, updaterConfig) {
    const args = [...argv];
    const explicitTarget = parseExplicitTarget(args);
    const shouldBuildUniversal = updaterConfig.macos?.universal !== false;

    if (process.platform === 'darwin' && !explicitTarget && shouldBuildUniversal) {
        args.push('--target', MACOS_UNIVERSAL_TARGET);
    }

    return args;
}

function resolveBundleDir(target) {
    if (target) {
        return path.join(PROJECT_ROOT, 'src-tauri', 'target', target, 'release', 'bundle');
    }
    return path.join(PROJECT_ROOT, 'src-tauri', 'target', 'release', 'bundle');
}

function writeUpdaterBuildInfo(env, target, bundleDir) {
    fs.mkdirSync(path.dirname(UPDATER_BUILD_INFO_PATH), { recursive: true });
    const buildInfo = {
        pub_date: env.DESKTOP_PUB_DATE,
        build_time_unix: env.DESKTOP_BUILD_TIME_UNIX,
        target: target || 'default',
        bundle_dir: bundleDir,
    };
    fs.writeFileSync(UPDATER_BUILD_INFO_PATH, `${JSON.stringify(buildInfo, null, 2)}\n`);
    console.log(`Wrote updater build info: ${UPDATER_BUILD_INFO_PATH}`);
}

function loadBuildEnv(baseEnv, target, bundleDir) {
    const nextEnv = { ...baseEnv };

    // Use a single canonical timestamp across build.rs and latest.json.
    if (!nextEnv.DESKTOP_BUILD_TIME_UNIX) {
        nextEnv.DESKTOP_BUILD_TIME_UNIX = Math.floor(Date.now() / 1000).toString();
    }
    if (!nextEnv.DESKTOP_PUB_DATE) {
        nextEnv.DESKTOP_PUB_DATE = new Date(
            Number(nextEnv.DESKTOP_BUILD_TIME_UNIX) * 1000
        ).toISOString();
    }
    if (!nextEnv.DESKTOP_UPDATER_PUB_DATE) {
        nextEnv.DESKTOP_UPDATER_PUB_DATE = nextEnv.DESKTOP_PUB_DATE;
    }

    writeUpdaterBuildInfo(nextEnv, target, bundleDir);

    if (process.platform === 'darwin' && nextEnv.CI === undefined) {
        nextEnv.CI = 'true';
        console.log('Defaulting CI=true on macOS to skip Finder AppleScript during DMG bundling (set CI=false to override).');
    }

    if (!nextEnv.TAURI_SIGNING_PRIVATE_KEY && fs.existsSync(PRIVATE_KEY_PATH)) {
        nextEnv.TAURI_SIGNING_PRIVATE_KEY = fs.readFileSync(PRIVATE_KEY_PATH, 'utf8').trim();
        console.log('Loaded Tauri updater signing key from src-tauri/updater-private.key');
    }

    if (!nextEnv.TAURI_SIGNING_PRIVATE_KEY_PASSWORD && fs.existsSync(PRIVATE_KEY_PASSWORD_PATH)) {
        nextEnv.TAURI_SIGNING_PRIVATE_KEY_PASSWORD = fs.readFileSync(PRIVATE_KEY_PASSWORD_PATH, 'utf8').trim();
    }

    if (!nextEnv.TAURI_SIGNING_PRIVATE_KEY) {
        console.error('\nMissing Tauri updater signing private key.');
        console.error('Provide it via TAURI_SIGNING_PRIVATE_KEY env var or generate a local key file:');
        console.error('  npx tauri signer generate -w src-tauri/updater-private.key');
        console.error('Remember to store the generated public key in src-tauri/tauri.conf.json (plugins.updater.pubkey)');
        console.error('and keep private key files ignored by git.\n');
        process.exit(1);
    }

    return nextEnv;
}

function ensureRustToolchain(env) {
    const result = spawnSync('cargo', ['--version'], {
        cwd: PROJECT_ROOT,
        env,
        encoding: 'utf8',
    });

    if (result.status === 0) {
        return;
    }

    console.error('\nRust/Cargo toolchain is required for Tauri desktop builds, but `cargo` was not found.');
    console.error('Install Rust with:');
    console.error('  curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh');
    console.error('Then restart your terminal or run:');
    console.error('  source "$HOME/.cargo/env"\n');
    process.exit(1);
}

function ensureRustTargets(targets, env) {
    const installed = spawnSync('rustup', ['target', 'list', '--installed'], {
        cwd: PROJECT_ROOT,
        env,
        encoding: 'utf8',
    });

    if (installed.status !== 0) {
        console.warn('Could not inspect installed Rust targets with rustup; continuing with Tauri build.');
        return;
    }

    const installedTargets = new Set(installed.stdout.split(/\r?\n/).filter(Boolean));
    const missingTargets = targets.filter((target) => !installedTargets.has(target));
    if (missingTargets.length === 0) {
        return;
    }

    console.log(`Installing Rust targets for macOS universal build: ${missingTargets.join(', ')}`);
    run('rustup', ['target', 'add', ...missingTargets], { env });
}

function resolveTauriCommand() {
    try {
        const cliJs = require.resolve('@tauri-apps/cli/tauri.js', { paths: [PROJECT_ROOT] });
        return { command: process.execPath, prefixArgs: [cliJs] };
    } catch (err) {
        // Fall through to local bin or PATH lookup.
    }

    const localBinName = process.platform === 'win32' ? 'tauri.cmd' : 'tauri';
    const localBinPath = path.join(PROJECT_ROOT, 'node_modules', '.bin', localBinName);
    if (fs.existsSync(localBinPath)) {
        return {
            command: localBinPath,
            prefixArgs: [],
            shell: process.platform === 'win32',
        };
    }

    return {
        command: process.platform === 'win32' ? 'tauri.cmd' : 'tauri',
        prefixArgs: [],
        shell: process.platform === 'win32',
    };
}

function main() {
    run(process.execPath, [path.join(__dirname, 'configure-updater.js')]);

    const updaterConfig = readUpdaterConfig();
    const buildArgs = getBuildArgs(process.argv.slice(2), updaterConfig);
    const resolvedTarget = parseExplicitTarget(buildArgs);
    const bundleDir = resolveBundleDir(resolvedTarget);

    const buildEnv = loadBuildEnv(process.env, resolvedTarget, bundleDir);
    ensureRustToolchain(buildEnv);

    if (process.platform === 'darwin' && resolvedTarget === MACOS_UNIVERSAL_TARGET) {
        ensureRustTargets(MACOS_UNIVERSAL_RUST_TARGETS, buildEnv);
    }

    const tauriCmd = resolveTauriCommand();
    run(
        tauriCmd.command,
        [...tauriCmd.prefixArgs, 'build', ...buildArgs],
        {
            env: buildEnv,
            shell: Boolean(tauriCmd.shell),
        }
    );
}

main();
