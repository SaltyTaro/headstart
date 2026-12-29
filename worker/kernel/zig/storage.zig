const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const names = @import("names.zig");
const runs = @import("runs.zig");
const Away = @import("Away.zig");
const Coming = @import("Coming.zig");
const Layer = @import("Layer.zig");

const E = kernel.E;

/// Opens a layer to hand its pages in, or to read them. One that is read is
/// whole; read `partly`, it may also be one told ahead (`Coming`) of which
/// some is still to come: what it has already stays as it is.
export fn virtax_storage_open(name: *const abi.Name, incoming: bool, partly: bool, layer: **Layer, size: *u64) callconv(.c) c_int {
    kernel.lock.hold();
    defer kernel.lock.release();
    if (!names.isValid(name)) return -E.INVAL;
    const found = Layer.find(name) orelse return @backingInt(abi.Failure.no_such_layer);
    if (incoming) {
        if (found.origin != .received or found.isWhole()) return -E.PERM;
        if (@cmpxchgStrong(bool, &found.filling, false, true, .acq_rel, .monotonic) != null) return -E.BUSY;
    } else {
        if (found.is == .own) return @backingInt(abi.Failure.not_shared);
        if (!found.isWhole() and !(partly and found.told() != null)) return -E.BUSY;
    }
    found.hold();
    layer.* = found;
    size.* = found.pages * kernel.page_size;
    return 0;
}

export fn virtax_storage_close(layer: *Layer, incoming: bool) callconv(.c) void {
    if (incoming) @atomicStore(bool, &layer.filling, false, .release);
    layer.put();
}

export fn virtax_storage_runs(layer: *Layer, to: u64, capacity: u64, count: *u64) callconv(.c) c_int {
    return runs.ofLayer(layer, to, capacity, count);
}

export fn virtax_storage_page(layer: *Layer, index: u64, bounce: *kernel.Page) callconv(.c) ?*kernel.Page {
    if (index >= layer.pages) return null;
    if (kernel.store.read(layer.store, index, bounce)) |page| return page;
    const file = layer.file orelse return null;
    if (kernel.store.isAbsent(layer.store, index)) return null;
    return if (kernel.file.readPage(file, index, bounce) > 0) bounce else null;
}

/// What a read says of a page it was not given: that the layer has none there
/// (NODATA), or not yet (BUSY), or that what was put away of it is not read.
export fn virtax_storage_lacks(layer: *const Layer, index: u64) callconv(.c) c_int {
    return switch (layer.has(index)) {
        .nothing => -E.NODATA,
        .to_come, .page => -E.BUSY,
        .away => -E.IO,
    };
}

/// Which of the 64 pages from `first` on the layer has, a bit for each, and of
/// which of the others it does not say: those still to come, and those of an
/// imported file that nobody read yet.
export fn virtax_storage_has(layer: *const Layer, first: u64, has: *u64, unsaid: *u64) callconv(.c) void {
    has.* = 0;
    unsaid.* = 0;
    for (0..@min(64, layer.pages -| first)) |nth| {
        const index = first + nth;
        const bit = @as(u64, 1) << @intCast(nth);
        switch (layer.has(index)) {
            .page, .away => has.* |= bit,
            .to_come => unsaid.* |= bit,
            .nothing => if (layer.file != null and !kernel.store.isAbsent(layer.store, index)) {
                unsaid.* |= bit;
            },
        }
    }
}

/// The pages `first` to `first + count` of the layer (at most a run's), each
/// in `pages[i]`: a page put away is read by runs of consecutive slots in
/// one read where it can (Away.readAway), into its bounce; any other as
/// `virtax_storage_page` reads it, NULL where the layer has none.
/// What reading a run keeps while it reads (about 2 KiB): on the heap, as the
/// read goes on through the file system and the block layer on this stack.
const Listed = struct {
    indices: [Away.run_pages]u64,
    /// Each page's entry, as the store says it (kernel.store.entry).
    slots: [Away.run_pages]u64,
    into: [Away.run_pages]*kernel.Page,
    done: [Away.run_pages]bool,
    at: [Away.run_pages]usize,
    read: [Away.run_pages]bool,
};

export fn virtax_storage_pages(layer: *Layer, first: u64, count: u64, bounces: [*]*kernel.Page, pages: [*]?*kernel.Page) callconv(.c) void {
    const many: usize = @intCast(@min(count, Away.run_pages));
    const scratch = kernel.heap.make(Listed) orelse {
        for (0..many) |offset| pages[offset] = virtax_storage_page(layer, first + offset, bounces[offset]);
        return;
    };
    defer kernel.heap.free(scratch);
    const indices = &scratch.indices;
    const slots = &scratch.slots;
    const into = &scratch.into;
    const done = &scratch.done;
    const at = &scratch.at;
    const read = &scratch.read;
    read.* = @splat(false);
    var listed: usize = 0;
    for (0..many) |offset| {
        const index = first + offset;
        if (index >= layer.pages) continue;
        const entry = switch (kernel.store.find(layer.store, index)) {
            .away => |entry| entry,
            .page, .nothing => continue,
        };
        indices[listed] = index;
        slots[listed] = entry;
        into[listed] = bounces[offset];
        done[listed] = false;
        at[listed] = offset;
        listed += 1;
    }
    if (listed >= 2) kernel.away.holdListed();
    if (listed >= 2) Away.readAway(layer.store, indices[0..listed], slots[0..listed], into[0..listed], done[0..listed]);
    for (done[0..listed], at[0..listed]) |was, offset| read[offset] = was;
    for (0..many) |offset| {
        pages[offset] = if (read[offset]) bounces[offset] else virtax_storage_page(layer, first + offset, bounces[offset]);
    }
}

/// The pages `first` on of a layer being handed in, at most `count` and
/// none past its end (`ready` says how many), for a write to copy its bytes
/// into: the page the layer has there already (`fresh[i]` false), or a new
/// page of zeros not yet in the layer (`fresh[i]` true), with room made for
/// all the new ones at once. Nothing is laid into the layer yet.
///
/// A layer told ahead (`Coming`) may lie under a machine that runs: a page it
/// has already, in memory or put away, stays as it is, since what is handed
/// in again is the same, and it is given as null. It takes no page it was not
/// told to have, and once forgotten it takes nothing more, so that whoever
/// hands it in stops.
export fn virtax_storage_ready(layer: *Layer, first: u64, count: u64, pages: [*]?*kernel.Page, fresh: [*]bool, ready: *u64) callconv(.c) c_int {
    const told = layer.told();
    if (told != null and !layer.isListed()) return -E.STALE;
    if (first >= layer.pages) return -E.NOSPC;
    const many = @min(count, layer.pages - first);
    var need: u64 = 0;
    for (0..many) |at| {
        const index = first + at;
        if (told) |coming| {
            if (!coming.has(index)) return -E.INVAL;
            pages[at] = null;
            fresh[at] = !layer.isThere(index);
        } else {
            pages[at] = kernel.store.get(layer.store, index);
            fresh[at] = pages[at] == null;
        }
        if (fresh[at]) need += 1;
    }
    if (need != 0 and Away.limited() and !Away.roomWithin(need, Away.room_bound_ms)) return -E.NOSPC;
    for (0..many) |at| {
        if (!fresh[at]) continue;
        pages[at] = kernel.page.new() orelse {
            for (0..at) |made| {
                if (fresh[made]) kernel.page.put(pages[made].?);
            }
            return -E.NOMEM;
        };
    }
    ready.* = many;
    return 0;
}

/// Lays the new pages of a write, its bytes copied in, into the layer in
/// one pass (`kernel.store.lay`): those laid become the layer's and are
/// marked touched; the rest stay the caller's to free.
export fn virtax_storage_lay(layer: *Layer, first: u64, count: u64, pages: [*]?*kernel.Page, fresh: [*]bool, offset: u64, bytes: u64, laid: *u64) callconv(.c) c_int {
    var added: u64 = 0;
    const answer = kernel.store.lay(layer.store, first, count, pages, fresh, offset, bytes, laid, &added);
    for (0..laid.*) |at| layer.touch(first + at);
    if (laid.* != 0) layer.laid(first, laid.*, added);
    return answer;
}

/// Whether the layer was told ahead of its pages: it takes whole pages only
/// then, as one that has some of its bytes is taken for all of it.
export fn virtax_storage_told(layer: *const Layer) callconv(.c) bool {
    return layer.told() != null;
}

/// Keeps what a layer being handed in will have, told ahead of its pages:
/// `coming`, which stays the caller's when this fails. A region may go over
/// the layer from then on, and a fault on a page still to come waits for it.
/// Told again, by whoever hands the layer in after one that went away, it
/// changes nothing, as what was laid before counts: the faults that wait ask
/// again, for what they asked of the one before. With nothing written
/// meanwhile.
export fn virtax_storage_expect(layer: *Layer, coming: *Coming) callconv(.c) c_int {
    if (!layer.isListed()) return -E.STALE;
    if (layer.told()) |before| {
        coming.free();
        kernel.waits.again(before.waits);
        return 0;
    }
    // Laid by one that told nothing. Counted one by one: how many are in
    // memory and how many are put away changes, not which there are.
    var index: u64 = 0;
    while (kernel.store.next(layer.store, &index)) : (index += 1) {
        if (coming.has(index)) coming.landed(1);
    }
    @atomicStore(?*Coming, &layer.coming, coming, .release);
    return 0;
}

/// The pages faults ask for, at most `capacity`; waits up to `wait_ms` for
/// one when none is asked for.
/// Refused once the layer is whole or forgotten: nothing more is wanted of it.
export fn virtax_storage_wanted(layer: *Layer, into: [*]u64, capacity: u64, wait_ms: u64, count: *u64) callconv(.c) c_int {
    const coming = layer.told() orelse return -E.INVAL;
    const seen = kernel.waits.asks(coming.waits);
    if (!layer.isListed()) return -E.STALE;
    if (layer.isWhole()) return -E.PERM;
    count.* = coming.take(into, capacity);
    if (count.* != 0 or wait_ms == 0) return 0;
    const answer = kernel.waits.serve(coming.waits, seen, wait_ms);
    if (answer != 0) return answer;
    if (!layer.isListed()) return -E.STALE;
    if (layer.isWhole()) return -E.PERM;
    count.* = coming.take(into, capacity);
    return 0;
}

/// The layer is whole: from here on a page it does not have is one it never
/// had, read from the layers below. So one told ahead of its pages is refused
/// while any of them lacks: a machine would read what was there before.
export fn virtax_storage_finish(layer: *Layer) callconv(.c) c_int {
    // Whoever opens it to hand it in finds it whole, or handed in still.
    kernel.lock.hold();
    defer kernel.lock.release();
    if (layer.told()) |coming| {
        if (!layer.isListed()) return -E.STALE;
        if (!coming.isAll()) return -E.NODATA;
    }
    layer.markWhole();
    @atomicStore(bool, &layer.filling, false, .release);
    return 0;
}
