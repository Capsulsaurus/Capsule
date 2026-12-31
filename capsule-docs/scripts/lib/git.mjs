// The one way the docs scripts and their tests start git.

import { execFileSync } from 'node:child_process';

/**
 * What tells git which repository to work on, before it looks at the folder it runs in. A push from
 * a linked worktree sets some of these for its hooks, and a `git init` in a scratch folder then
 * rewrites the repository that is being pushed.
 */
const NAMES_A_REPOSITORY = [
    'GIT_DIR',
    'GIT_WORK_TREE',
    'GIT_INDEX_FILE',
    'GIT_COMMON_DIR',
    'GIT_OBJECT_DIRECTORY',
    'GIT_PREFIX',
];

/**
 * Run git on the repository of the folder it runs in, whatever the environment names.
 *
 * @param {string[]} args
 * @param {import('node:child_process').ExecFileSyncOptionsWithStringEncoding} options
 * @returns {string} What it printed.
 */
export function git(args, options) {
    const env = { ...process.env };
    for (const name of NAMES_A_REPOSITORY) delete env[name];
    return execFileSync('git', args, { ...options, env });
}
