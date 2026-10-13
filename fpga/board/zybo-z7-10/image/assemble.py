#!/usr/bin/env python3
"""Assemble and inspect regular image files inside the isolated builder container."""
from __future__ import annotations

import gzip
import hashlib
import json
from pathlib import Path
import shutil
import struct
import subprocess
import zlib

OUT = Path("/out")
LINUX = Path("/linux-ro")


def run(*command: str, cwd: Path = OUT) -> bytes:
    result = subprocess.run(command, cwd=cwd, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, check=False)
    if result.returncode:
        raise RuntimeError(f"{command[0]} failed ({result.returncode}):\n{result.stdout.decode(errors='replace')}")
    return result.stdout


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def put(root: Path, name: str, text: str) -> None:
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def dt_string(path: Path, node: str, property_name: str) -> str:
    return run("fdtget", "-t", "s", str(path), node, property_name).decode().strip()


def dt_numbers(path: Path, node: str, property_name: str) -> list[int]:
    return [int(value, 16) for value in run("fdtget", "-t", "x", str(path), node, property_name).decode().split()]


def elf_segments(path: Path) -> list[tuple[int, bytes]]:
    data = path.read_bytes()
    offset = struct.unpack_from("<I", data, 28)[0]
    stride, count = struct.unpack_from("<HH", data, 42)
    segments = []
    for index in range(count):
        header = struct.unpack_from("<8I", data, offset + index * stride)
        if header[0] == 1 and header[4]:
            segments.append((header[3], data[header[1]:header[1] + header[4]]))
    return segments


def check_boot_container() -> dict[str, object]:
    data = (OUT / "boot/BOOT.bin").read_bytes()
    header = struct.unpack_from("<11I", data, 0x20)
    assert header[:2] == (0xAA995566, 0x584C4E58)
    assert (~sum(header[:-1])) & 0xFFFFFFFF == header[-1]
    assert header[2] == 0 and 0 < header[5] <= 192 * 1024
    iht, pht = struct.unpack_from("<II", data, 0x98)
    assert struct.unpack_from("<I", data, iht + 4)[0] == 3
    partitions = []
    for index, destination in enumerate((0x10, 0x20, 0x10)):
        section = struct.unpack_from("<16I", data, pht + index * 64)
        assert (~sum(section[:-1])) & 0xFFFFFFFF == section[-1]
        assert section[6:8] == (destination, 1)
        start, length = section[5] * 4, section[2] * 4
        assert length and start + length <= len(data)
        partitions.append((section[4], data[start:start + length]))
    for index, file in ((0, OUT / "hardware/tunnel_zybo_z7_10_fsbl.elf"), (2, OUT / "boot/u-boot.elf")):
        load, partition = partitions[index]
        for address, contents in elf_segments(file):
            assert address >= load
            assert partition[address - load:address - load + len(contents)] == contents
    bit = (OUT / "hardware/tunnel_zybo_z7_10.bit").read_bytes()
    offset = 2 + struct.unpack_from(">H", bit)[0]
    assert struct.unpack_from(">H", bit, offset)[0] == 1
    offset += 2
    for tag in b"abcd":
        assert bit[offset] == tag
        length = struct.unpack_from(">H", bit, offset + 1)[0]
        offset += 3 + length
    assert bit[offset] == ord("e")
    length = struct.unpack_from(">I", bit, offset + 1)[0]
    payload = bit[offset + 5:offset + 5 + length]
    assert len(payload) == length and length % 4 == 0
    swapped = b"".join(payload[index:index + 4][::-1] for index in range(0, length, 4))
    assert partitions[1][1][:length] == swapped
    uboot_dtb = (OUT / "boot/u-boot.dtb").read_bytes()
    assert any(uboot_dtb in contents for _, contents in elf_segments(OUT / "boot/u-boot.elf"))
    assert "digilent,zynq-zybo-z7" in dt_string(OUT / "boot/u-boot.dtb", "/", "compatible")
    assert partitions[2][0] == 0x04000000
    return {"fsbl_load_segments_match": True, "pl_bit_payload_matches": True,
            "uboot_load_segments_match": True, "uboot_loaded_zybo_dtb": True,
            "partition_header_checksums": True, "image_order": ["FSBL", "PL", "U-Boot"]}


def check_uimage(path: Path, image_type: int) -> None:
    data = path.read_bytes()
    header = struct.unpack_from(">7I4B32s", data)
    assert header[0] == 0x27051956 and header[7:10] == (5, 2, image_type)
    check = bytearray(data[:64])
    check[4:8] = b"\0" * 4
    assert zlib.crc32(check) == header[1]
    assert len(data) == 64 + header[3]
    assert zlib.crc32(data[64:]) == header[6]
    if image_type == 2:
        assert header[4:6] == (0x8000, 0x8000)


def build_dt(identity: dict[str, object]) -> dict[str, object]:
    base, size = int(identity["base_address"]), int(identity["bytes"])
    name, map_name = str(identity["uio_name"]), str(identity["map_name"])
    node = f"/tunnel-pl/{name}@{base:x}"
    source = OUT / "boot/tunnel-zybo-z7-10.dts"
    source.write_text(f'''// Generated from the matching Tunnel XSA hardware handoff.
#include "xilinx/zynq-zybo-z7.dts"
/ {{
    model = "Tunnel media test - Digilent Zybo Z7-10";
    tunnel-pl {{
        compatible = "simple-bus";
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        {name}@{base:x} {{
            compatible = "generic-uio";
            linux,uio-name = "{name}";
            reg = <0x{base:x} 0x{size:x}>;
            reg-names = "{map_name}";
            clocks = <&clkc 15>;
            clock-names = "aclk";
            status = "okay";
        }};
    }};
}};
&clkc {{
    // Keep FSBL's 25 MHz FCLK0 enabled; do not change its rate during probe.
    fclk-enable = <1>;
}};
&ethernet_phy {{
    reset-gpios = <&gpio0 54 GPIO_ACTIVE_LOW>;
    reset-assert-us = <10000>;
    reset-deassert-us = <80000>;
}};
''')
    kernel = LINUX / "kernel"
    preprocessed = run("gcc", "-E", "-P", "-x", "assembler-with-cpp", "-nostdinc",
                       "-undef", "-D__DTS__", "-I", str(kernel / "arch/arm/boot/dts"),
                       "-I", str(kernel / "include"), str(source))
    (OUT / "boot/tunnel-zybo-z7-10.preprocessed.dts").write_bytes(preprocessed)
    dtb = OUT / "boot/tunnel-zybo-z7-10.dtb"
    run("dtc", "-@", "-I", "dts", "-O", "dtb", "-o", str(dtb), str(OUT / "boot/tunnel-zybo-z7-10.preprocessed.dts"))
    assert dt_numbers(dtb, node, "reg") == [base, size]
    assert dt_string(dtb, node, "linux,uio-name") == name
    assert dt_string(dtb, node, "reg-names") == map_name
    assert dt_string(dtb, node, "compatible") == "generic-uio"
    clock_node = dt_string(dtb, "/__symbols__", "clkc")
    phandle = dt_numbers(dtb, clock_node, "phandle")[0]
    assert dt_numbers(dtb, node, "clocks") == [phandle, 15]
    assert dt_numbers(dtb, clock_node, "fclk-enable") == [1]
    assert dt_numbers(dtb, clock_node, "ps-clk-frequency") == [int(identity["ps_clock_hz"])]
    # Verify how this exact kernel obtains the two sysfs names.
    driver = (kernel / "drivers/uio/uio_pdrv_genirq.c").read_text()
    of_address = (kernel / "drivers/of/address.c").read_text()
    assert '"linux,uio-name"' in driver and "uiomem->name = r->name;" in driver
    assert '"reg-names"' in of_address and "r->name = name" in of_address
    assert "UIO_IRQ_NONE" in driver
    return {"node": node, "reg": [base, size], "uio_name": name, "map_name": map_name,
            "clock_hz": identity["clock_hz"], "ps_clock_hz": identity["ps_clock_hz"],
            "no_irq": True, "dtb_sha256": digest(dtb)}


def build_root(identity: dict[str, object], release: str) -> dict[str, object]:
    root = OUT / "root"
    root.mkdir()
    run("tar", "--numeric-owner", "-xpf", str(LINUX / "base-rootfs.tar"), "-C", str(root))
    if (root / "lib/modules").exists():
        shutil.rmtree(root / "lib/modules")
    shutil.copytree(LINUX / "modules/lib/modules", root / "lib/modules", symlinks=True)
    # Kernel build paths must not escape into sibling workspaces in the rootfs.
    for name in ("build", "source"):
        link = root / "lib/modules" / release / name
        if link.is_symlink():
            link.unlink()
    put(root, "etc/hostname", "tunnel-zybo-test\n")
    put(root, "etc/issue", "Tunnel Zybo Z7-10 isolated bench test image\\n\\l\n")
    put(root, "etc/systemd/system/serial-getty@ttyPS0.service.d/tunnel.conf",
        "[Service]\nExecStart=\nExecStart=-/bin/sh -l\nType=simple\n")
    # This image has a documented direct root shell only on the physical UART.
    # Keep password logins locked and start no network or media test service.
    shadow = root / "etc/shadow"
    entries = shadow.read_text().splitlines()
    for index, entry in enumerate(entries):
        fields = entry.split(":")
        if fields[0] == "root":
            fields[1] = "*"
            entries[index] = ":".join(fields)
    shadow.write_text("\n".join(entries) + "\n")
    shadow.chmod(0o600)
    network = root / "etc/systemd/network"
    if network.exists():
        shutil.rmtree(network)
    network.mkdir()
    masked = ["systemd-networkd.service", "systemd-networkd.socket",
              "systemd-networkd-wait-online.service", "systemd-network-generator.service",
              "systemd-resolved.service", "systemd-timesyncd.service", "sshd.service",
              "ssh.service", "dropbear.service"]
    for name in masked:
        path = root / "etc/systemd/system" / name
        path.unlink(missing_ok=True)
        path.symlink_to("/dev/null")
    for name in ("tunnel", "tunnel-uio-test"):
        shutil.copy2(OUT / "bin" / name, root / "usr/bin" / name)
        (root / "usr/bin" / name).chmod(0o755)
    put(root, "etc/tunnel/handoff.json", json.dumps(identity, indent=2) + "\n")
    shutil.copy2(OUT / "OPERATOR.md", root / "root/TUNNEL-OPERATOR.md")
    put(root, "usr/bin/tunnel-uio-info", '''#!/bin/sh
set -eu
found=0
for device in /sys/class/uio/uio*; do
    [ -f "$device/name" ] || continue
    [ "$(cat "$device/name")" = "media" ] || continue
    [ "$(cat "$device/maps/map0/name")" = "reg0" ] || continue
    printf '%s name=%s map=%s address=%s bytes=%s offset=%s\\n' \\
        "/dev/${device##*/}" "$(cat "$device/name")" "$(cat "$device/maps/map0/name")" \\
        "$(cat "$device/maps/map0/addr")" "$(cat "$device/maps/map0/size")" "$(cat "$device/maps/map0/offset")"
    found=1
done
[ "$found" = 1 ]
''')
    (root / "usr/bin/tunnel-uio-info").chmod(0o755)
    run("depmod", "-b", str(root), release)
    assert not list((root / "etc/systemd/system").rglob("*tunnel*.service"))
    assert not list(root.rglob("observer*.service"))
    assert all((root / "etc/systemd/system" / name).is_symlink() for name in masked)
    rootfs = OUT / "rootfs.ext4"
    run("mkfs.ext4", "-F", "-L", "TUNNEL_ROOT", "-d", str(root), str(rootfs), "256M")
    run("e2fsck", "-fn", str(rootfs))
    run("tar", "--numeric-owner", "-cpf", str(OUT / "rootfs.tar"), "-C", str(root), ".")
    reopened = OUT / "check-root"
    reopened.mkdir()
    for name in ("tunnel", "tunnel-uio-test"):
        run("debugfs", "-R", f"dump /usr/bin/{name} {reopened / name}", str(rootfs))
        assert digest(reopened / name) == digest(OUT / "bin" / name)
    return {"ext4_checked": True, "installed_binary_hashes_match": True,
            "root_password_locked": True, "physical_uart_root_shell": True,
            "network_services_masked": masked, "automatic_media_tests": False,
            "kernel_modules_release": release}


def build_sd() -> dict[str, object]:
    boot = OUT / "boot"
    boot_cmd = boot / "boot.cmd"
    boot_cmd.write_text("setenv bootargs 'console=ttyPS0,115200 earlycon root=/dev/mmcblk0p2 rw rootwait net.ifnames=0 uio_pdrv_genirq.of_id=generic-uio'\n"
        "if fatload mmc 0:1 0x02000000 uImage; then\n"
        "    if fatload mmc 0:1 0x03000000 tunnel-zybo-z7-10.dtb; then\n"
        "        bootm 0x02000000 - 0x03000000\n    fi\nfi\n"
        "echo 'Tunnel boot failed; inspect this SD image through the UART console'\n")
    run("mkimage", "-A", "arm", "-O", "linux", "-T", "script", "-C", "none",
        "-n", "Tunnel Zybo Z7-10 bench", "-d", str(boot_cmd), str(boot / "boot.scr"))
    boot_fat = OUT / "boot.vfat"
    with boot_fat.open("xb") as stream:
        stream.truncate(64 * 1024 * 1024)
    run("mkfs.vfat", "-F", "32", "-n", "TUNNEL", str(boot_fat))
    files = ["BOOT.bin", "uImage", "tunnel-zybo-z7-10.dtb", "boot.scr"]
    for name in files:
        run("mcopy", "-i", str(boot_fat), str(boot / name), "::" + name)
    run("fsck.vfat", "-n", str(boot_fat))
    sector_size = 512
    entries = [(2048, boot_fat.stat().st_size // sector_size, 0x0C, 0x80, boot_fat),
               (2048 + boot_fat.stat().st_size // sector_size,
                (OUT / "rootfs.ext4").stat().st_size // sector_size, 0x83, 0, OUT / "rootfs.ext4")]
    mbr = bytearray(sector_size)
    for index, (start, count, kind, flag, _) in enumerate(entries):
        # LBA is authoritative. Saturated CHS is conventional for modern readers.
        mbr[446 + index * 16:462 + index * 16] = struct.pack("<B3sB3sII", flag,
            b"\xfe\xff\xff", kind, b"\xfe\xff\xff", start, count)
    mbr[510:512] = b"\x55\xaa"
    sd = OUT / "sdcard.img"
    with sd.open("xb") as stream:
        stream.truncate((entries[-1][0] + entries[-1][1]) * sector_size)
        stream.seek(0)
        stream.write(mbr)
        for start, _, _, _, source in entries:
            stream.seek(start * sector_size)
            with source.open("rb") as data:
                shutil.copyfileobj(data, stream)
    partitions: list[dict[str, object]] = []
    with sd.open("rb") as stream:
        disk_mbr = stream.read(sector_size)
        assert disk_mbr == mbr
        for index, (start, count, kind, flag, source) in enumerate(entries):
            stream.seek(start * sector_size)
            hasher = hashlib.sha256()
            remaining = count * sector_size
            while remaining:
                data = stream.read(min(1024 * 1024, remaining))
                assert data
                remaining -= len(data)
                hasher.update(data)
            assert hasher.hexdigest() == digest(source)
            partitions.append({"number": index + 1, "start_sector": start,
                "sectors": count, "type": kind, "bootable": bool(flag), "sha256": hasher.hexdigest()})
    check_boot = OUT / "check-boot"
    check_boot.mkdir()
    for name in files:
        run("mcopy", "-i", str(boot_fat), "::" + name, str(check_boot / name))
        assert digest(check_boot / name) == digest(boot / name)
    with sd.open("rb") as source, (OUT / "sdcard.img.gz").open("xb") as destination:
        with gzip.GzipFile(filename="", mode="wb", fileobj=destination, mtime=0) as compressed:
            shutil.copyfileobj(source, compressed)
    return {"sector_bytes": sector_size, "partitions": partitions,
            "sd_bytes": sd.stat().st_size, "fat_files_verified": files,
            "partition_hashes_match": True, "fat_checked": True}


def main() -> None:
    inputs = json.loads((OUT / "image-input.json").read_text())
    sdk = "/opt/Xilinx/2025.2/gnu/aarch32/lin/gcc-arm-linux-gnueabi/bin/arm-linux-gnueabihf-gcc"
    strict = ["-O2", "-mcpu=cortex-a9", "-mfpu=neon", "-mfloat-abi=hard", "-std=c11",
              "-Wall", "-Wextra", "-Werror", "-Wconversion", "-Wshadow", "-pedantic", "-static"]
    run(sdk, *strict, str(OUT / "tunnel_uio_test.c"), "-o", str(OUT / "bin/tunnel-uio-test"))
    dt = build_dt(inputs["handoff"])
    boot = check_boot_container()
    check_uimage(OUT / "boot/uImage", 2)
    root = build_root(inputs["handoff"], inputs["kernel_release"])
    sd = build_sd()
    check_uimage(OUT / "boot/boot.scr", 6)
    versions = {"gcc": run(sdk, "--version").decode().splitlines()[0],
                "dtc": run("dtc", "--version").decode().strip(),
                "mkimage": run("mkimage", "-V").decode().strip(),
                "e2fsprogs": run("mke2fs", "-V").decode().strip()}
    (OUT / "image-check.json").write_text(json.dumps({"passed": True, "device_tree": dt,
        "rootfs": root, "sd_image": sd, "boot_container": boot, "tool_versions": versions,
        "strict_client_crosscompile": strict, "physical_hardware_tested": False}, indent=2) + "\n")
    print("PASS matching DTB, UIO identities, rootfs, boot FAT and SD partitions")


if __name__ == "__main__":
    main()
