//! What is still to come of a layer being handed in: the pages it will have,
//! told ahead of them, so that a machine may start over the layer at once.
//! A fault on a page still to come asks for it here and waits; whoever hands
//! the layer in takes what is asked for and lays those pages first.

const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const Layer = @import("Layer.zig");

const E = kernel.E;
const page_size = kernel.page_size;

const Coming = @This();

/// A bit for each page the layer will have.
expected: [*]u64,
pages: u64,
/// How many pages it will have, and how many of them it has.
count: u64,
laid: u64,
/// A bit for each page a fault asked for and nobody took yet, and one for
/// each word of those that may have any.
asked: [*]u64,
asked_in: [*]u64,
waits: *kernel.Waits,

fn words(bits: u64) u64 {
    return @max(1, (bits + 63) / 64);
}

fn bit(index: u64) u64 {
    return @as(u64, 1) << @intCast(index % 64);
}

/// Nothing told yet, for a layer of `pages`.
export fn virtax_coming_new(layer: *const Layer) callconv(.c) ?*Coming {
    const coming = kernel.heap.make(Coming) orelse return null;
    const expected = kernel.heap.words(words(layer.pages)) orelse {
        kernel.heap.free(coming);
        return null;
    };
    const asked = kernel.heap.words(words(layer.pages) + words(words(layer.pages))) orelse {
        kernel.heap.free(expected);
        kernel.heap.free(coming);
        return null;
    };
    const waits = kernel.waits.new() orelse {
        kernel.heap.free(asked);
        kernel.heap.free(expected);
        kernel.heap.free(coming);
        return null;
    };
    coming.* = .{ .expected = expected, .pages = layer.pages, .count = 0, .laid = 0, .asked = asked, .asked_in = asked + words(layer.pages), .waits = waits };
    return coming;
}

export fn virtax_coming_free(coming: *Coming) callconv(.c) void {
    coming.free();
}

pub fn free(coming: *Coming) void {
    kernel.waits.free(coming.waits);
    kernel.heap.free(coming.asked);
    kernel.heap.free(coming.expected);
    kernel.heap.free(coming);
}

/// Takes `count` more of the runs told, in bytes, each past the one before,
/// which ended at the page `end`. A caller that tells them for ever is
/// stopped at the layer's end.
export fn virtax_coming_tell(coming: *Coming, runs: [*]const abi.Pages, count: u64, end: *u64) callconv(.c) c_int {
    for (runs[0..count]) |run| {
        if (run.size == 0 or run.from % page_size != 0 or run.size % page_size != 0) return -E.INVAL;
        const first = run.from / page_size;
        const many = run.size / page_size;
        if (first < end.* or first >= coming.pages or many > coming.pages - first) return -E.INVAL;
        coming.expect(first, many);
        end.* = first + many;
    }
    return 0;
}

fn expect(coming: *Coming, first: u64, many: u64) void {
    var at = first;
    while (at < first + many) {
        const low: u6 = @intCast(at % 64);
        const taken = @min(first + many - at, 64 - @as(u64, low));
        const bits = if (taken == 64) ~@as(u64, 0) else (@as(u64, 1) << @intCast(taken)) - 1;
        coming.expected[at / 64] |= bits << low;
        at += taken;
    }
    coming.count += many;
}

/// Whether the layer will have the page at `index`.
pub fn has(coming: *const Coming, index: u64) bool {
    if (index >= coming.pages) return false;
    return coming.expected[index / 64] & bit(index) != 0;
}

/// Counts `many` pages laid into the layer for the first time.
pub fn landed(coming: *Coming, many: u64) void {
    if (many != 0) _ = @atomicRmw(u64, &coming.laid, .Add, many, .acq_rel);
}

/// Whether every page the layer will have was laid.
pub fn isAll(coming: *const Coming) bool {
    return @atomicLoad(u64, &coming.laid, .acquire) >= coming.count;
}

/// Asks for the page at `index` ahead of the rest.
pub fn ask(coming: *Coming, index: u64) void {
    if (index >= coming.pages) return;
    const word = index / 64;
    _ = @atomicRmw(u64, &coming.asked[word], .Or, bit(index), .acq_rel);
    // After the page's own bit, so that whoever takes this one finds that.
    const was = @atomicRmw(u64, &coming.asked_in[word / 64], .Or, bit(word), .acq_rel);
    if (was & bit(word) == 0) kernel.waits.asked(coming.waits);
}

/// Takes the pages asked for, at most `capacity`: what there is no room for
/// stays asked for.
pub fn take(coming: *Coming, into: [*]u64, capacity: u64) u64 {
    var count: u64 = 0;
    var at: u64 = 0;
    while (at < words(words(coming.pages)) and count < capacity) : (at += 1) {
        if (@atomicLoad(u64, &coming.asked_in[at], .acquire) == 0) continue;
        var left = @atomicRmw(u64, &coming.asked_in[at], .Xchg, 0, .acq_rel);
        while (left != 0) : (left &= left - 1) {
            const word = at * 64 + @ctz(left);
            var pages = @atomicRmw(u64, &coming.asked[word], .Xchg, 0, .acq_rel);
            while (pages != 0 and count < capacity) : (pages &= pages - 1) {
                into[count] = word * 64 + @ctz(pages);
                count += 1;
            }
            if (pages == 0) continue;
            _ = @atomicRmw(u64, &coming.asked[word], .Or, pages, .acq_rel);
            _ = @atomicRmw(u64, &coming.asked_in[at], .Or, left, .acq_rel);
            return count;
        }
    }
    return count;
}

/// Whether nobody waits for the page at `index` of `layer` any more: it is
/// there, or it never comes, as the layer is forgotten and no machine is over
/// it any more.
export fn virtax_coming_there(layer: *const Layer, index: u64) callconv(.c) bool {
    return layer.isThere(index) or layer.isWhole() or !layer.isListed();
}

/// Asks for the page at `index` and waits, with no lock held and the layer
/// held, until it is there, or for a second (c/waits.c says what else ends
/// the wait). It is asked for each time, so that a page asked of a server that
/// went away is asked of the one after it. Whoever faulted then looks again
/// at what is mapped there, since that may have changed. Says whether it may
/// look at once, or is to end first.
pub fn wait(coming: *Coming, layer: *const Layer, index: u64, interruptible: bool) bool {
    if (virtax_coming_there(layer, index)) return true;
    coming.ask(index);
    return kernel.waits.wait(coming.waits, layer, index, interruptible) == 0;
}
