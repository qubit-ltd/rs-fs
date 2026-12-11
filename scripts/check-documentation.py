#!/usr/bin/env python3
"""Verify documentation metadata and package-relative Markdown links."""
from pathlib import Path
import re
import os
import subprocess
import tomllib
import unicodedata
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]


def check_documentation_checkout_scope(root=ROOT):
    """Keep the documentation workflow scoped to the current repository."""
    for relative in ('README.md', 'README.zh_CN.md'):
        content = (root / relative).read_text(encoding='utf-8')
        match = re.search(r'<!-- source-layout -->\n(.*?)(?=\n```)', content, re.S)
        assert match, f'{relative}: missing marked source-layout tree'
        documented = set(re.findall(r'[├└]── ([A-Za-z0-9_-]+)/', match.group(1)))
        assert 'rs-fs' in documented, f'{relative}: source layout must include this repository'
    workflow = (root / '.github/workflows/documentation-examples.yml').read_text(encoding='utf-8')
    assert 'repository:' not in workflow, '.github/workflows/documentation-examples.yml: checkout must use the current repository'


def markdown_documents():
    """Return every Markdown document shipped by this crate."""
    return sorted(path for path in (ROOT / 'doc').glob('*.md') if not path.name.startswith(('design-', 'implementation-plan-'))) + [ROOT / 'README.md', ROOT / 'README.zh_CN.md']


def check_redact_dependency_description(root=ROOT):
    """Require both READMEs to name rs-redact's core dependency series."""
    manifest = tomllib.loads((root / 'Cargo.toml').read_text(encoding='utf-8'))
    requirement = manifest['dependencies']['qubit-redact']
    if isinstance(requirement, dict):
        requirement = requirement['version']
    version = re.search(r'(?<![0-9])([0-9]+)\.([0-9]+)', requirement)
    assert version, f'Cargo.toml: cannot derive qubit-redact version series from {requirement!r}'
    requirement_text = re.escape(requirement)
    description = re.compile(
        r'rs-redact.{0,100}qubit-redact.{0,40}(?:'
        + r'(?:(?P<marker>[`"\'])' + requirement_text + r'(?P=marker)'
        + r'|“' + requirement_text + r'”'
        + r'|‘' + requirement_text + r'’'
        + r')'
        + r'(?![0-9A-Za-z_+-]|\.[0-9])'
        + r'|'
        + requirement_text + r'(?![0-9A-Za-z_+-]|\.[0-9])'
        + r'(?![`"\'’”)]*\s*,\s*(?:[<>=~^]|[0-9]))'
        + r')',
        re.S,
    )
    for relative in ('README.md', 'README.zh_CN.md'):
        content = (root / relative).read_text(encoding='utf-8')
        assert description.search(content), (
            f'{relative}: rs-redact must be described as the qubit-redact {version.group(1)}.'
            f'{version.group(2)} requirement ({requirement})'
        )


def check_versions_and_structure():
    """Keep shipped documentation aligned with package metadata."""
    check_redact_dependency_description()
    manifest = tomllib.loads((ROOT / 'Cargo.toml').read_text())
    version = manifest['package']['version']
    major_minor = '.'.join(version.split('.')[:2])
    for path in markdown_documents():
        content = path.read_text()
        relative = path.relative_to(ROOT)
        assert major_minor in content, f'{relative}: missing current package version {major_minor}'


def markdown_anchors(text: str) -> set[str]:
    """Collect heading slugs and explicit HTML id/name anchors from Markdown."""
    anchors = set()
    automatic = set()
    duplicate_counts = {}
    lines = text.splitlines()
    in_fence = False
    fence_char = ''
    fence_size = 0

    def add_heading(value):
        value = re.sub(r'<[^>]*>', '', value)
        value = re.sub(r'!?\[([^]]*)\]\([^)]*\)', r'\1', value)
        value = re.sub(r'!?\[([^]]*)\]\[[^]]*\]', r'\1', value)
        value = re.sub(r'[`*_~]', '', value)
        slug_chars = []
        for char in value.lower().strip():
            category = unicodedata.category(char)
            if char.isspace():
                slug_chars.append('-')
            elif category[0] in ('L', 'N') or char == '-':
                slug_chars.append(char)
        base = ''.join(slug_chars)
        if not base:
            return
        suffix = duplicate_counts.get(base, 0)
        slug = base if suffix == 0 else f'{base}-{suffix}'
        while slug in automatic:
            suffix += 1
            slug = f'{base}-{suffix}'
        duplicate_counts[base] = suffix + 1
        automatic.add(slug)
        anchors.add(slug)

    previous = None
    for line in lines:
        fence = re.match(r'^ {0,3}(`{3,}|~{3,})', line)
        if fence:
            marker = fence.group(1)
            if not in_fence:
                in_fence = True
                fence_char, fence_size = marker[0], len(marker)
            elif marker[0] == fence_char and len(marker) >= fence_size and not line.strip().strip(marker[0]).strip():
                in_fence = False
            previous = None
            continue
        if in_fence:
            continue

        for match in re.finditer(r'\bid\s*=\s*(["\'])(.*?)\1|\bname\s*=\s*(["\'])(.*?)\3', line, re.I):
            anchors.add(match.group(2) if match.group(2) is not None else match.group(4))

        atx = re.match(r'^ {0,3}#{1,6}(?:[ \t]+|$)(.*?)[ \t]*#*[ \t]*$', line)
        if atx:
            add_heading(atx.group(1))
            previous = None
            continue
        setext = re.match(r'^ {0,3}(=+|-+)[ \t]*$', line)
        if setext and previous is not None and previous.strip():
            add_heading(previous.strip())
            previous = None
            continue
        previous = line
    return anchors


def check_markdown_fragment(text: str, fragment: str, location: str) -> None:
    """Fail with link context when a Markdown fragment has no matching anchor."""
    if fragment and fragment not in markdown_anchors(text):
        raise AssertionError(f'{location}: missing Markdown fragment #{fragment}')


def check_package_scope(files):
    """Reject internal planning and design records in the published package."""
    excluded = [
        name for name in files
        if Path(name).match('doc/design-*.md')
        or Path(name).match('doc/implementation-plan-*.md')
    ]
    assert not excluded, f'internal documents included in package: {", ".join(sorted(excluded))}'


def check_package_links():
    """Require local destinations and their Markdown fragments in the package."""
    manifest_root = Path(os.environ['QUBIT_FS_SIBLING_ROOT']) / 'rs-fs' if 'QUBIT_FS_SIBLING_ROOT' in os.environ else ROOT
    result = subprocess.run(['cargo', 'package', '--list', '--allow-dirty', '--locked', '--manifest-path', str(manifest_root / 'Cargo.toml')], capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    files = set(result.stdout.splitlines())
    check_package_scope(files)
    assert not any('target' in Path(name).parts for name in files), 'package includes build output'
    documents = [str(path.relative_to(ROOT)) for path in markdown_documents()]
    for relative in set(documents):
        assert relative in files, f'{relative}: missing from package'
        content = (ROOT / relative).read_text()
        for destination in re.findall(r'\]\(([^)\s]+)\)', content):
            if re.match(r'[a-zA-Z][a-zA-Z0-9+.-]*:', destination):
                continue
            target, separator, fragment = destination.partition('#')
            fragment = unquote(fragment) if separator else ''
            if not target:
                target = relative
            resolved = (ROOT / relative).parent.joinpath(target).resolve()
            assert resolved.is_relative_to(ROOT), f'{relative}: link escapes package: {target}'
            package_path = str(resolved.relative_to(ROOT))
            assert package_path in files, f'{relative}: link not packaged: {target}'
            if separator and fragment and resolved.suffix.lower() == '.md':
                target_content = resolved.read_text(encoding='utf-8')
                check_markdown_fragment(target_content, fragment, f'{relative}: {destination} -> {package_path}')


if __name__ == '__main__':
    check_versions_and_structure()
    check_documentation_checkout_scope()
    check_package_links()
    print('Documentation metadata and package links resolve.')
