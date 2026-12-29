//! The order in which a machine first touched its memory since its region was
//! made here, page by page. A machine that starts needs again, and in much
//! the same order, what it needed when it last started: whoever saves its
//! memory puts that where it is read first.

const kernel = @import("kernel.zig");

const E = kernel.E;

const Trail = @This();

/// The pages faulted on, in order, each as its number and one: nought where
/// whoever took the place has not written it yet. A page the machine read and
/// then wrote may be there twice: whoever reads this looks at the first.
order: [*]u32,
/// How many are kept at most.
most: u64,

/// Ahead of the order lies how many places were taken, in a cache line of its
/// own: every fault that is noted writes it, and would take the line from all
/// others each time if it lay in the region, whose fields every fault reads.
const ahead = 64 / @sizeOf(u32);

fn taken(trail: *const Trail) *u64 {
    return @ptrCast(@alignCast(trail.order - ahead));
}

/// The first 64 MiB a machine touches are kept: more than it needs to start,
/// and to do for the first time what it is started for. A larger one works
/// with more: a thirty-second of its memory, up to 256 MiB.
const least_kept = 16384;
const most_kept = 65536;

/// How many are kept of a region of `pages`.
pub fn kept(pages: u64) u64 {
    // None is numbered that does not fit: past 16 TiB.
    if (pages >= 1 << 32) return 0;
    return @min(2 * pages, @min(@max(pages / 32, least_kept), most_kept));
}

/// An empty one, for a region of `pages`.
pub fn create(pages: u64) ?Trail {
    const place = kernel.heap.many(u32, ahead + kept(pages)) orelse return null;
    return .{ .order = place + ahead, .most = kept(pages) };
}

pub fn free(trail: *const Trail) void {
    kernel.heap.free(trail.order - ahead);
}

/// The machine has the page at `index` now, which it faulted on. On every
/// fault: once the trail is full it costs one read.
pub fn note(trail: *const Trail, index: u64) void {
    if (@atomicLoad(u64, trail.taken(), .monotonic) >= trail.most) return;
    const at = @atomicRmw(u64, trail.taken(), .Add, 1, .monotonic);
    if (at < trail.most) @atomicStore(u32, &trail.order[at], @intCast(index + 1), .release);
}

/// Forgets the order so far, which says nothing of what the machine needs as
/// it starts again: its boot's, or that of whoever moved it here and filled
/// its memory. A page noted meanwhile may be lost.
pub fn restart(trail: *const Trail) void {
    @atomicStore(u64, trail.taken(), trail.most, .release);
    for (trail.order[0..trail.most]) |*noted| @atomicStore(u32, noted, 0, .monotonic);
    @atomicStore(u64, trail.taken(), 0, .release);
}

/// Copies the order so far to the caller, at most `capacity` pages; with no
/// lock held, as the copy may fault.
pub fn tell(trail: *const Trail, to: u64, capacity: u64, count: *u64) c_int {
    const many = @min(@min(trail.most, capacity), @atomicLoad(u64, trail.taken(), .acquire));
    if (many != 0 and kernel.heap.copyToUser(to, trail.order, many * @sizeOf(u32)) != 0) return -E.FAULT;
    count.* = many;
    return 0;
}
