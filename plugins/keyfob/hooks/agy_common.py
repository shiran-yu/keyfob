"""Shared environment and path helpers for the Antigravity CLI (agy) hooks."""

import glob
import json
import os


DECLARATION_RELATIVES = (
    "keyfob.json",
    os.path.join(".antigravity-plugin", "keyfob.json"),
    os.path.join(".agents", "keyfob.json"),
)


def home_dir(env=None):
    source = os.environ if env is None else env
    return source.get("HOME") or os.path.expanduser("~")


def config_dir(env=None):
    source = os.environ if env is None else env
    explicit = source.get("KEYFOB_CONFIG_DIR")
    if explicit:
        return explicit
    xdg = source.get("XDG_CONFIG_HOME")
    base = xdg if xdg else os.path.join(home_dir(source), ".config")
    return os.path.join(base, "keyfob")


def data_dir(env=None):
    source = os.environ if env is None else env
    explicit = source.get("KEYFOB_DATA_DIR")
    if explicit:
        return explicit
    xdg = source.get("XDG_DATA_HOME")
    base = xdg if xdg else os.path.join(home_dir(source), ".local", "share")
    return os.path.join(base, "keyfob")


def _declared_in(root):
    for relative in DECLARATION_RELATIVES:
        candidate = os.path.join(root, relative)
        if os.path.isfile(candidate):
            return candidate
    return None


def _workspace_roots(event):
    if not isinstance(event, dict):
        return []
    roots = []
    cwd = event.get("cwd")
    if isinstance(cwd, str) and cwd:
        roots.append(cwd)
    workspace_paths = event.get("workspacePaths")
    if isinstance(workspace_paths, list):
        for path in workspace_paths:
            if isinstance(path, str) and path and path not in roots:
                roots.append(path)
    return roots


def agy_plugin_declaration_paths(event=None, env=None):
    source = os.environ if env is None else env
    paths = []
    existing = source.get("KEYFOB_DECLARATIONS")
    if existing:
        for entry in existing.split(os.pathsep):
            if not entry:
                continue
            candidate = os.path.join(entry, "keyfob.json") if os.path.isdir(entry) else entry
            if os.path.isfile(candidate):
                paths.append(candidate)

    if source.get("KEYFOB_NO_PLUGINS") != "1":
        gemini_config = source.get("GEMINI_CONFIG_DIR") or os.path.join(home_dir(source), ".gemini", "config")
        plugins_dir = os.path.join(gemini_config, "plugins")
        if os.path.isdir(plugins_dir):
            for entry in sorted(os.listdir(plugins_dir)):
                plugin_path = os.path.join(plugins_dir, entry)
                if os.path.isdir(plugin_path):
                    found = _declared_in(plugin_path)
                    if found:
                        paths.append(found)

        for start in _workspace_roots(event):
            cur = os.path.abspath(start)
            while True:
                for rel in (os.path.join(".agents", "plugins"), os.path.join(".agent", "plugins")):
                    ws_plugins = os.path.join(cur, rel)
                    if os.path.isdir(ws_plugins):
                        for entry in sorted(os.listdir(ws_plugins)):
                            plugin_path = os.path.join(ws_plugins, entry)
                            if os.path.isdir(plugin_path):
                                found = _declared_in(plugin_path)
                                if found:
                                    paths.append(found)
                parent = os.path.dirname(cur)
                if os.path.exists(os.path.join(cur, ".git")) or parent == cur:
                    break
                cur = parent

        plugin_root = source.get("PLUGIN_ROOT")
        if plugin_root:
            found = _declared_in(plugin_root)
            if found:
                paths.append(found)

    return list(dict.fromkeys(paths))


def agy_env(event=None, hook_host="antigravity", base_env=None):
    env = dict(os.environ if base_env is None else base_env)
    paths = agy_plugin_declaration_paths(event=event, env=env)
    if paths:
        env["KEYFOB_DECLARATIONS"] = os.pathsep.join(paths)
    if hook_host is None:
        env.pop("KEYFOB_HOOK_HOST", None)
    else:
        env["KEYFOB_HOOK_HOST"] = hook_host
    return env


def expand_path(raw, env=None, cwd=None):
    if not isinstance(raw, str) or not raw.strip():
        return None
    home = home_dir(env)
    if raw == "~":
        expanded = home
    elif raw.startswith("~/"):
        expanded = os.path.join(home, raw[2:])
    elif raw.startswith("$HOME/"):
        expanded = os.path.join(home, raw[6:])
    elif raw.startswith("${HOME}/"):
        expanded = os.path.join(home, raw[8:])
    else:
        expanded = raw
    if not os.path.isabs(expanded):
        if isinstance(cwd, str) and os.path.isabs(cwd):
            expanded = os.path.join(cwd, expanded)
        else:
            return None
    return os.path.normpath(expanded)


def protected_paths(event=None, env=None):
    source = os.environ if env is None else env
    paths = [os.path.normpath(data_dir(source))]
    decl_files = sorted(glob.glob(os.path.join(config_dir(source), "declarations.d", "*.json")))
    decl_files.extend(agy_plugin_declaration_paths(event=event, env=source))
    for decl_file in dict.fromkeys(decl_files):
        try:
            with open(decl_file, "r", encoding="utf-8") as handle:
                doc = json.load(handle)
        except (OSError, ValueError, TypeError):
            continue
        guard_cfg = doc.get("guard") if isinstance(doc, dict) else None
        deny_paths = guard_cfg.get("deny_paths") if isinstance(guard_cfg, dict) else None
        if isinstance(deny_paths, list):
            for entry in deny_paths:
                resolved = expand_path(entry, env=source)
                if resolved and resolved not in paths:
                    paths.append(resolved)
    return paths


def find_protected_path(raw, event=None, env=None):
    source = os.environ if env is None else env
    cwd = event.get("cwd") if isinstance(event, dict) else None
    target = expand_path(raw, env=source, cwd=cwd)
    if not target:
        return None
    for protected in protected_paths(event=event, env=source):
        try:
            if os.path.commonpath([target, protected]) == protected:
                return protected
        except ValueError:
            continue
    return None


def tilde(path, env=None):
    home = os.path.normpath(home_dir(env))
    norm = os.path.normpath(path)
    if norm == home:
        return "~"
    prefix = home.rstrip(os.sep) + os.sep
    if norm.startswith(prefix):
        return "~/" + norm[len(prefix):]
    return norm
