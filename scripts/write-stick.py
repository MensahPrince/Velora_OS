#!/usr/bin/env python3
"""Write target/stick.img over a whole USB stick, which ERASES the stick.

    scripts/make-stick.sh -k /dev/sdX          (makes it, for that stick's size)
    sudo scripts/write-stick.py /dev/sdX

It only writes to a USB stick (a file is taken too, for tests), shows what's
on it, and asks first. Only what's in use is written: of a volume of 28 GB
that's half a gigabyte. Then it reads all of that back.
"""
import json, os, stat, struct, subprocess, sys, time

MIB = 1 << 20
IMAGE = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'target', 'stick.img')


def fail(why):
    sys.exit(f'write-stick.py: {why}')


def lsblk(device):
    out = subprocess.run(['lsblk', '-Jbo', 'NAME,PATH,TYPE,TRAN,SIZE,VENDOR,MODEL,LABEL,FSTYPE,MOUNTPOINTS', device], capture_output=True, text=True)
    if out.returncode:
        fail(f'lsblk knows nothing about {device}')
    return json.loads(out.stdout)['blockdevices'][0]


def partitions(image):
    """(type, first byte, bytes) of each."""
    image.seek(0)
    sector = image.read(512)
    if len(sector) < 512 or sector[510:] != b'\x55\xaa':
        fail('target/stick.img is damaged')
    found = []
    for at in range(446, 510, 16):
        kind, start, count = sector[at + 4], *struct.unpack_from('<II', sector, at + 8)
        if kind:
            found.append((kind, start * 512, count * 512))
    return found


def used(image, start):
    """The parts of the ext2 volume at `start` that are in use, by its own
    maps: its structures are, and those have to be written even where they're
    zeros, or what the stick had there before would be taken for them."""
    image.seek(start + 1024)
    sb = image.read(1024)
    inodes, blocks, _, _, _, first, size = struct.unpack_from('<7I', sb, 0)
    per_group, = struct.unpack_from('<I', sb, 32)
    if sb[56:58] != b'\x53\xef':
        fail('target/stick.img has no volume for files')
    size = 1024 << size
    groups = (blocks - first + per_group - 1) // per_group
    image.seek(start + (first + 1) * size)
    table = image.read(groups * 32)
    runs = [[0, first]] if first else []
    for group in range(groups):
        image.seek(start + struct.unpack_from('<I', table, group * 32)[0] * size)
        bits = image.read(size)
        base = first + group * per_group
        for bit in range(min(per_group, blocks - base)):
            if bits[bit >> 3] >> (bit & 7) & 1:
                if runs and sum(runs[-1]) == base + bit:
                    runs[-1][1] += 1
                else:
                    runs.append([base + bit, 1])
    return [(start + at * size, count * size) for at, count in runs]


def pieces(runs):
    for at, length in runs:
        while length:
            now = min(length, 4 * MIB)
            yield at, now
            at, length = at + now, length - now


def main():
    if len(sys.argv) != 2 or sys.argv[1].startswith('-'):
        sys.exit(__doc__)
    target = os.path.realpath(sys.argv[1])
    try:
        image = open(IMAGE, 'rb')
        mode = os.stat(target).st_mode
    except OSError as why:
        fail(why)
    needed = os.path.getsize(IMAGE)
    parts = partitions(image)
    if [kind for kind, _, _ in parts] != [0x0C, 0x83]:
        fail("target/stick.img doesn't keep files: make it with make-stick.sh -k")

    mounted = []
    if stat.S_ISBLK(mode):
        disk = lsblk(target)
        if disk['type'] != 'disk':
            fail(f'{target} is a part of a disk: name the whole of it')
        if disk['tran'] != 'usb':
            fail(f"{target} isn't a USB stick, so it stays as it is")
        size = disk['size']
        what = ' '.join((disk[key] or '').strip() for key in ('vendor', 'model'))
        print(f'{target}: {what}, {size / 1e9:.1f} GB. On it now:')
        for part in disk.get('children') or [disk]:
            places = [place for place in part['mountpoints'] if place]
            mounted += [(part['path'], place) for place in places]
            print(f"  {part['path']}: {part['fstype'] or 'nothing known'}, called {part['label'] or 'nothing'}, {part['size'] / 1e9:.1f} GB" + ('' if places else ", not mounted, so what's in it can't be shown"))
            for place in places:
                if place in ('/', '/home', '/boot', '/boot/efi') or place.startswith('['):
                    fail(f'{place} is on it: this system is using it')
                for name in sorted(os.listdir(place))[:40]:
                    print(f'      {name}')
    elif stat.S_ISREG(mode):
        size = os.path.getsize(target)
        print(f'{target}: a file, {size / 1e9:.1f} GB.')
    else:
        fail(f'{target} is no stick')
    if size < needed:
        fail(f'it has {size} bytes, and target/stick.img needs {needed}: make it with make-stick.sh -k {target}')

    print('\nALL of that will be gone, and Velora in its place.')
    try:
        answer = input(f'To go on, type {target}: ')
    except EOFError:
        answer = ''
    if answer.strip() != target:
        fail('nothing was written')
    for path, place in mounted:
        if subprocess.run(['umount', place]).returncode:
            fail(f'{path} is in use at {place}: nothing was written')

    volume = parts[1][1]
    # The start comes last: until then there's nothing to take for whole.
    runs = [(MIB, volume - MIB)] + used(image, volume) + [(0, MIB)]
    total = sum(length for _, length in runs)
    flags = os.O_RDWR | (os.O_EXCL if stat.S_ISBLK(mode) else 0)
    stick = os.open(target, flags)
    for writing in (True, False):
        done, begun, shown = 0, time.time(), 0
        for at, length in pieces(runs):
            image.seek(at)
            data = image.read(length)
            if writing:
                view = memoryview(data)
                while view:
                    count = os.pwrite(stick, view, at + length - len(view))
                    view = view[count:]
                if done // (64 * MIB) != (done + length) // (64 * MIB):
                    os.fsync(stick)
            elif os.pread(stick, length, at) != data:
                fail(f"what's at {at} isn't what was written: is the stick broken?")
            done += length
            if sys.stdout.isatty() and time.time() - shown > 0.5:
                shown = time.time()
                print(f"\r{'Writing' if writing else 'Checking'}: {done // MIB} of {total // MIB} MB ", end='', flush=True)
        os.fsync(stick)
        # So that it's read from the stick, not from memory.
        os.posix_fadvise(stick, 0, 0, os.POSIX_FADV_DONTNEED)
        print(f"{chr(13) if sys.stdout.isatty() else ''}{'Written' if writing else 'Checked'}: {total // MIB} MB in {time.time() - begun:.0f} s      ")
    os.close(stick)
    if stat.S_ISBLK(mode):
        subprocess.run(['blockdev', '--rereadpt', target], stderr=subprocess.DEVNULL)
    print('Done: Velora is on it, and keeps its files there.')


main()
