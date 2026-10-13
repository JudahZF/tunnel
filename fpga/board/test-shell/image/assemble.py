#!/usr/bin/env python3
"""Assemble a new regular SD image using the finished manual image read-only."""
from __future__ import annotations
import importlib.util
import json
from pathlib import Path
import shutil
import sys

sys.dont_write_bytecode = True
OUT = Path('/out')
CACHE = Path('/cache-ro')
spec = importlib.util.spec_from_file_location('reference_assembler', CACHE/'assemble.py')
assert spec and spec.loader
reference = importlib.util.module_from_spec(spec)
spec.loader.exec_module(reference)
reference.OUT = OUT
run = reference.run


def device_tree(identity: dict[str, object]) -> dict[str, object]:
    dtb = OUT/'boot/tunnel-zybo-z7-10.dtb'
    shutil.copy2(CACHE/'boot/tunnel-zybo-z7-10.dtb',dtb)
    clkc = reference.dt_string(dtb,'/__symbols__','clkc')
    phandle = reference.dt_numbers(dtb,clkc,'phandle')[0]
    names = {device['uio_name'] for device in identity['devices']}
    if 'media' not in names:
        run('fdtput','-r',str(dtb),'/tunnel-pl/media@43c10000')
    for device in identity['devices']:
        name = device['uio_name']
        base, size = device['base_address'],device['bytes']
        node = f'/tunnel-pl/{name}@{base:x}'
        if name!='media':
            run('fdtput','-c',str(dtb),node)
        for property_name,value in [('compatible','generic-uio'),('linux,uio-name',name),
                                    ('reg-names',device['map_name']),('clock-names','aclk'),('status','okay')]:
            run('fdtput','-t','s',str(dtb),node,property_name,value)
        run('fdtput','-t','x',str(dtb),node,'reg',f'{base:x}',f'{size:x}')
        run('fdtput','-t','x',str(dtb),node,'clocks',f'{phandle:x}','f')
        assert reference.dt_numbers(dtb,node,'reg')==[base,size]
        assert reference.dt_string(dtb,node,'linux,uio-name')==name
        assert reference.dt_string(dtb,node,'reg-names')==device['map_name']
        assert reference.dt_numbers(dtb,node,'clocks')==[phandle,15]
        assert not run('fdtget','-p',str(dtb),node).decode().splitlines().count('interrupts')
    run('fdtput','-t','s',str(dtb),'/','model','Tunnel Zybo Z7-10 clock and Ethernet logic bench')
    run('fdtput','-t','x',str(dtb),clkc,'fclk-enable','1')
    assert reference.dt_numbers(dtb,clkc,'ps-clk-frequency')==[identity['ps_clock_hz']]
    run('dtc','-I','dtb','-O','dts','-o',str(OUT/'boot/tunnel-zybo-z7-10.dts'),str(dtb))
    return {'full_board_dtb_preserved':True,'hwh_devices_verified':identity['devices'],
            'fclk0_hz':25000000,'no_uio_irqs':True,'sha256':reference.digest(dtb)}


def root_filesystem(identity: dict[str, object]) -> dict[str, object]:
    root=OUT/'root'
    root.mkdir()
    run('tar','--numeric-owner','-xpf',str(CACHE/'rootfs.tar'),'-C',str(root))
    shutil.copy2(OUT/'bin/tunnel-bench',root/'usr/bin/tunnel-bench')
    (root/'usr/bin/tunnel-bench').chmod(0o755)
    (root/'etc/hostname').write_text('tunnel-zybo-clock-net\n')
    (root/'etc/issue').write_text('Tunnel Zybo Z7-10 clock/network logic bench\\n\\l\n')
    (root/'etc/tunnel/handoff.json').write_text(json.dumps(identity,indent=2)+'\n')
    shutil.copy2(OUT/'OPERATOR.md',root/'root/TUNNEL-OPERATOR.md')
    names=' '.join(device['uio_name'] for device in identity['devices'])
    (root/'usr/bin/tunnel-uio-info').write_text('''#!/bin/sh
set -eu
for device in /sys/class/uio/uio*; do
    [ -f "$device/name" ] || continue
    name=$(cat "$device/name")
    case " NAMES " in *" $name "*) ;; *) continue ;; esac
    printf '%s name=%s map=%s address=%s bytes=%s offset=%s\\n' \\
        "/dev/${device##*/}" "$name" "$(cat "$device/maps/map0/name")" \\
        "$(cat "$device/maps/map0/addr")" "$(cat "$device/maps/map0/size")" \\
        "$(cat "$device/maps/map0/offset")"
done
'''.replace('NAMES',names))
    (root/'usr/bin/tunnel-uio-info').chmod(0o755)
    # Preserve the previously checked UART-only, no-network-service rootfs.
    masked=['systemd-networkd.service','systemd-networkd.socket','systemd-networkd-wait-online.service',
            'systemd-network-generator.service','systemd-resolved.service','systemd-timesyncd.service',
            'sshd.service','ssh.service','dropbear.service']
    assert all((root/'etc/systemd/system'/name).is_symlink() and
               (root/'etc/systemd/system'/name).readlink()==Path('/dev/null') for name in masked)
    assert next(line.split(':')[1] for line in (root/'etc/shadow').read_text().splitlines() if line.startswith('root:'))=='*'
    assert not list((root/'etc/systemd/system').rglob('*tunnel*.service'))
    run('mkfs.ext4','-F','-L','TUNNEL_ROOT','-d',str(root),str(OUT/'rootfs.ext4'),'256M')
    run('e2fsck','-fn',str(OUT/'rootfs.ext4'))
    run('tar','--numeric-owner','-cpf',str(OUT/'rootfs.tar'),'-C',str(root),'.')
    check=OUT/'check-root'
    check.mkdir()
    run('debugfs','-R',f'dump /usr/bin/tunnel-bench {check/"tunnel-bench"}',str(OUT/'rootfs.ext4'))
    assert reference.digest(check/'tunnel-bench')==reference.digest(OUT/'bin/tunnel-bench')
    return {'ext4_checked':True,'installed_client_hash_matches':True,'root_password_locked':True,
            'network_services_masked':masked,'automatic_test_writes':False,'cached_rootfs_read_only':True}


def main() -> None:
    identity=json.loads((OUT/'handoff.json').read_text())
    sdk='/opt/Xilinx/2025.2/gnu/aarch32/lin/gcc-arm-linux-gnueabi/bin/arm-linux-gnueabihf-gcc'
    strict=['-O2','-mcpu=cortex-a9','-mfpu=neon','-mfloat-abi=hard','-std=c11','-Wall','-Wextra','-Werror',
            '-Wconversion','-Wshadow','-pedantic','-static']
    run(sdk,*strict,str(OUT/'client/tunnel_bench.c'),'-o',str(OUT/'bin/tunnel-bench'))
    dt=device_tree(identity)
    boot=reference.check_boot_container()
    reference.check_uimage(OUT/'boot/uImage',2)
    root=root_filesystem(identity)
    sd=reference.build_sd()
    reference.check_uimage(OUT/'boot/boot.scr',6)
    checks={'passed':True,'device_tree':dt,'boot_container':boot,'rootfs':root,'sd_image':sd,
            'physical_hardware_tested':False,'strict_c_flags':strict,
            'tool_versions':{'gcc':run(sdk,'--version').decode().splitlines()[0],
                             'dtc':run('dtc','--version').decode().strip(),
                             'mkimage':run('mkimage','-V').decode().strip()}}
    (OUT/'image-check.json').write_text(json.dumps(checks,indent=2)+'\n')
    print('PASS full board DTB + HWH UIO, strict static ARM client, matching FSBL/bit BOOT.bin, rootfs and SD regular files')

if __name__=='__main__':
    main()
