"""Bind the Windows runner's actual native MSVC toolchain (never Git link.exe)."""
import os
from pathlib import Path
from typing import Mapping

LINKER_KEY = 'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER'
SDK_KEYS = ('LIB', 'LIBPATH', 'INCLUDE', 'VCToolsInstallDir', 'VCINSTALLDIR', 'VSINSTALLDIR',
            'WindowsSdkDir', 'WindowsSDKVersion', 'UniversalCRTSdkDir', 'UCRTVersion')
SYSTEM_KEYS = ('ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432', 'ProgramData', 'SystemDrive')

def compile_environment(base: Mapping[str, str], source=None, *, windows=None):
    if windows is None:
        windows = os.name == 'nt'
    if not windows:
        return {}
    source = os.environ if source is None else source
    # The trusted runner step prepares only these VS/SDK values. Do not
    # inherit arbitrary Cargo flags, a compiler wrapper or Git Bash's linker.
    env = {key: source[key] for key in SDK_KEYS + SYSTEM_KEYS if source.get(key)}
    if not all(env.get(k) for k in ('LIB', 'LIBPATH', 'INCLUDE', 'VCToolsInstallDir',
                                    'VCINSTALLDIR', 'VSINSTALLDIR', 'WindowsSdkDir')):
        raise ValueError('native MSVC/SDK environment missing')
    tools = Path(env['VCToolsInstallDir']).resolve(strict=True)
    install = Path(env['VSINSTALLDIR']).resolve(strict=True)
    if not tools.is_relative_to(install) or not tools.is_dir():
        raise ValueError('MSVC tools outside selected VS installation')
    expected = tools / 'bin' / 'Hostx64' / 'x64' / 'link.exe'
    declared = Path(source.get('KLEIO225_MSVC_LINKER', ''))
    if declared != expected or expected.resolve(strict=True) != expected or not expected.is_file():
        raise ValueError('MSVC linker is not exact selected x64 tool')
    env[LINKER_KEY] = str(expected)
    # Native-C/C++ helpers may look up cl.exe/lib.exe through PATH as well.
    env['PATH'] = str(expected.parent) + os.pathsep + base['PATH']
    return env
