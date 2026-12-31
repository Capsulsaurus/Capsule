import {
    mkdirSync,
    mkdtempSync,
    readFileSync,
    realpathSync,
    rmSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { git } from './git.mjs';

// git prints the real path, and the folder for temporary files is a link on macOS.
const root = realpathSync(mkdtempSync(join(tmpdir(), 'capsule-git-')));

afterEach(() => {
    vi.unstubAllEnvs();
    rmSync(root, { recursive: true, force: true });
});

// As in a hook of a push from a linked worktree, whose repository was made a bare one by this.
it('leaves the repository alone that the environment names', () => {
    const [named, scratch] = ['named', 'scratch'].map((name) => {
        const dir = join(root, name);
        mkdirSync(dir);
        return dir;
    });
    const run = (args, cwd) => git(args, { cwd, encoding: 'utf8' });
    run(['init', '-q'], named);
    const config = join(named, '.git', 'config');
    const before = readFileSync(config, 'utf8');

    vi.stubEnv('GIT_DIR', join(named, '.git'));
    vi.stubEnv('GIT_INDEX_FILE', join(named, '.git', 'index'));
    run(['init', '-q'], scratch);
    expect(run(['rev-parse', '--absolute-git-dir'], scratch).trim()).toBe(
        join(scratch, '.git'),
    );
    expect(readFileSync(config, 'utf8')).toBe(before);
});
