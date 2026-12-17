//! Where tools keep what they download or build, by the variable each tool reads. Both halves
//! point these at one place shared by the jobs that may share it.

pub const CACHES: &[(&str, &str)] = &[
    // The runner's own tool cache (setup-node, setup-python, setup-go, ...).
    ("RUNNER_TOOL_CACHE", "tool"),
    ("AGENT_TOOLSDIRECTORY", "tool"),
    // Python
    ("UV_CACHE_DIR", "uv"),
    ("UV_PYTHON_INSTALL_DIR", "uv-python"),
    ("PIP_CACHE_DIR", "pip"),
    ("POETRY_CACHE_DIR", "poetry"),
    ("PIPENV_CACHE_DIR", "pipenv"),
    ("PDM_CACHE_DIR", "pdm"),
    ("PRE_COMMIT_HOME", "pre-commit"),
    // JavaScript
    ("npm_config_cache", "npm"),
    ("npm_config_store_dir", "pnpm-store"),
    ("YARN_CACHE_FOLDER", "yarn"),
    ("BUN_INSTALL_CACHE_DIR", "bun"),
    ("COREPACK_HOME", "corepack"),
    ("DENO_DIR", "deno"),
    ("TURBO_CACHE_DIR", "turbo"),
    ("NX_CACHE_DIRECTORY", "nx"),
    // Browsers and other large binaries tests download
    ("PLAYWRIGHT_BROWSERS_PATH", "playwright"),
    ("CYPRESS_CACHE_FOLDER", "cypress"),
    ("PUPPETEER_CACHE_DIR", "puppeteer"),
    ("ELECTRON_CACHE", "electron"),
    // Go
    ("GOMODCACHE", "go-mod"),
    ("GOCACHE", "go-build"),
    // JVM
    ("GRADLE_USER_HOME", "gradle"),
    ("COURSIER_CACHE", "coursier"),
    // .NET
    ("NUGET_PACKAGES", "nuget"),
    // C and C++
    ("CCACHE_DIR", "ccache"),
    ("SCCACHE_DIR", "sccache"),
    ("VCPKG_DEFAULT_BINARY_CACHE", "vcpkg"),
    ("CONAN_HOME", "conan"),
    // Others
    ("COMPOSER_CACHE_DIR", "composer"),
    ("PUB_CACHE", "dart-pub"),
    ("ZIG_GLOBAL_CACHE_DIR", "zig"),
    ("HF_HOME", "huggingface"),
    // Lean: toolchains (elan). Lake's build state is in the tree (.lake) and is kept per slot.
    ("ELAN_HOME", "elan"),
];
