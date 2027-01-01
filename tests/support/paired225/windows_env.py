"""Bind the Windows runner's actual native MSVC toolchain (never Git link.exe)."""
import argparse
import os
from pathlib import Path
import re
import stat
from typing import Mapping

LINKER_KEY = 'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER'
SDK_KEYS = ('LIB', 'LIBPATH', 'INCLUDE', 'VCToolsInstallDir', 'VCINSTALLDIR', 'VSINSTALLDIR',
            'WindowsSdkDir', 'WindowsSDKVersion', 'UniversalCRTSdkDir', 'UCRTVersion')
OPTIONAL_SDK_KEYS = ('NETFXSDKDir', 'FrameworkDir64', 'FrameworkVersion64')
SYSTEM_KEYS = ('ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432', 'ProgramData', 'SystemDrive')


def ordinary_path(value, *, directory=True):
    path = Path(value)
    if not path.is_absolute() or path.resolve(strict=True) != path:
        raise ValueError('native toolchain path alias or relative path')
    for parent in (path, *path.parents):
        info = parent.lstat()
        is_dir = directory or parent != path
        if (not (stat.S_ISDIR(info.st_mode) if is_dir else stat.S_ISREG(info.st_mode))
                or getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT):
            raise ValueError('native toolchain path contains nonordinary entry')
    return path


def version(value):
    # VsDevCmd reports SDK version with an optional terminal backslash.
    value = value.rstrip('\\/')
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+){1,3}', value):
        raise ValueError('invalid native toolchain version')
    return value


def selected_install(value, source):
    install = ordinary_path(value)
    program_files = ordinary_path(source.get('ProgramFiles', ''))
    if (install.parent != program_files / 'Microsoft Visual Studio' / '2022'
            or install.name not in ('Enterprise', 'Professional', 'Community', 'BuildTools')):
        raise ValueError('VS 2022 installation outside native runner program files')
    return install


def search_paths(value, allowed, mandatory):
    entries = value.split(';')
    if entries[-1] == '':
        entries.pop()
    if not entries or any(not p for p in entries):
        raise ValueError('empty native search-path entry')
    paths = {ordinary_path(p) for p in entries}
    if not paths.issubset(allowed):
        raise ValueError('native search path outside selected SDK version/architecture')
    if not mandatory.issubset(paths):
        raise ValueError('native search path missing required x64 SDK entries')


def compile_environment(base: Mapping[str, str], source=None, *, windows=None):
    if windows is None:
        windows = os.name == 'nt'
    if not windows:
        return {}
    source = os.environ if source is None else source
    # The trusted runner step prepares only these VS/SDK values. Do not
    # inherit arbitrary Cargo flags, a compiler wrapper or Git Bash's linker.
    env = {key: source[key] for key in SDK_KEYS + OPTIONAL_SDK_KEYS + SYSTEM_KEYS if source.get(key)}
    if not all(env.get(k) for k in SDK_KEYS + ('ProgramFiles(x86)',)):
        raise ValueError('native MSVC/SDK environment missing')
    install = selected_install(source.get('KLEIO225_VS_INSTALL', ''), env)
    if ordinary_path(env['VSINSTALLDIR']) != install:
        raise ValueError('developer environment differs from selected vswhere installation')
    vc = ordinary_path(env['VCINSTALLDIR'])
    tools = ordinary_path(env['VCToolsInstallDir'])
    if vc != install / 'VC' or tools != vc / 'Tools' / 'MSVC' / version(tools.name):
        raise ValueError('native MSVC tools outside exact selected VC installation')
    kits = ordinary_path(Path(env['ProgramFiles(x86)']) / 'Windows Kits')
    sdk = ordinary_path(env['WindowsSdkDir'])
    ucrt = ordinary_path(env['UniversalCRTSdkDir'])
    if sdk != kits / '10' or ucrt != sdk:
        raise ValueError('native SDK outside default runner Windows Kits 10')
    sdk_v = version(env['WindowsSDKVersion'])
    ucrt_v = version(env['UCRTVersion'])
    sdk_inc, sdk_lib = sdk / 'Include' / sdk_v, sdk / 'Lib' / sdk_v
    ucrt_inc, ucrt_lib = ucrt / 'Include' / ucrt_v, ucrt / 'Lib' / ucrt_v
    # Admit only exact search families, not arbitrary descendants of trusted
    # roots: a leading x86 or stale SDK directory would shadow the required x64
    # entries even when every required path is still present.
    includes = {tools / 'include', ucrt_inc / 'ucrt', sdk_inc / 'shared', sdk_inc / 'um'}
    libraries = {tools / 'lib' / 'x64', ucrt_lib / 'ucrt' / 'x64', sdk_lib / 'um' / 'x64'}
    libpaths = {tools / 'lib' / 'x64'}
    allow_include = includes | {tools / 'atlmfc' / 'include', vc / 'Auxiliary' / 'VS' / 'include',
                                sdk_inc / 'winrt', sdk_inc / 'cppwinrt'}
    allow_lib = libraries | {tools / 'atlmfc' / 'lib' / 'x64', vc / 'Auxiliary' / 'VS' / 'lib' / 'x64'}
    allow_libpath = libpaths | {tools / 'atlmfc' / 'lib' / 'x64', vc / 'Auxiliary' / 'VS' / 'lib' / 'x64',
                                sdk / 'UnionMetadata' / sdk_v, sdk / 'References' / sdk_v}
    # VsDevCmd's x64 environment also supplies this architecture-neutral
    # managed store reference directory in LIBPATH (not native LIB/INCLUDE).
    allow_libpath.add(tools / 'lib' / 'x86' / 'store' / 'references')
    if env.get('NETFXSDKDir'):
        netfx = ordinary_path(env['NETFXSDKDir'])
        if netfx != kits / 'NETFXSDK' / version(netfx.name):
            raise ValueError('unrecognized NETFX SDK identity')
        allow_include.add(netfx / 'include' / 'um')
        allow_lib.add(netfx / 'lib' / 'um' / 'x64')
    if env.get('FrameworkDir64') or env.get('FrameworkVersion64'):
        system = ordinary_path(base.get('SystemRoot', base.get('SYSTEMROOT', '')))
        framework = ordinary_path(env.get('FrameworkDir64', ''))
        if framework != system / 'Microsoft.NET' / 'Framework64':
            raise ValueError('unrecognized NET Framework64 installation')
        framework_v = env.get('FrameworkVersion64', '')
        if not framework_v.startswith('v') or version(framework_v[1:]) != framework_v[1:]:
            raise ValueError('unrecognized NET Framework64 version')
        allow_libpath.add(framework / framework_v)
    search_paths(env['INCLUDE'], allow_include, includes)
    search_paths(env['LIB'], allow_lib, libraries)
    search_paths(env['LIBPATH'], allow_libpath, libpaths)
    expected = tools / 'bin' / 'Hostx64' / 'x64' / 'link.exe'
    if ordinary_path(source.get('KLEIO225_MSVC_LINKER', ''), directory=False) != expected:
        raise ValueError('MSVC linker is not exact selected x64 tool')
    for helper in ('cl.exe', 'lib.exe'):
        ordinary_path(expected.parent / helper, directory=False)
    env[LINKER_KEY] = str(expected)
    # Native-C/C++ helpers may look up cl.exe/lib.exe through PATH as well.
    env['PATH'] = str(expected.parent) + os.pathsep + base['PATH']
    return env


if __name__ == '__main__':
    # Used before the workflow executes discovery or the developer batch file.
    parser = argparse.ArgumentParser()
    parser.add_argument('kind', choices=('ordinary-file', 'installation'))
    parser.add_argument('path')
    args = parser.parse_args()
    if args.kind == 'ordinary-file':
        ordinary_path(args.path, directory=False)
    else:
        selected_install(args.path, os.environ)
