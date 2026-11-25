# Upstream source

The source was restored from Starry-OS axfs-ng-vfs commit
[`0247038deef8e6c8a466a67689bcad66ca7a28e0`](https://github.com/Starry-OS/axfs-ng-vfs/tree/0247038deef8e6c8a466a67689bcad66ca7a28e0).
This revision exposes the generic `Filesystem<M>` and `Mountpoint<M>` interfaces used by xin-os.

The manifest accepts `log` 0.4 so the restored crate can use the version in the
runner's lockfile. The Rust source is unchanged from the cited revision.
