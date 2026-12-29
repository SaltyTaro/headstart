#include <linux/atomic.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/wait.h>

#include "virtax.h"

/*
 * Who waits on a layer still being handed in: the faults that need a page of
 * it, each until that page is laid, and whoever lays them, until a fault asks
 * for one. A machine may have hundreds of faults waiting while pages are laid
 * thousands of times a second, so a page laid wakes only who waits for it.
 */
struct virtax_waits {
	wait_queue_head_t faults;
	wait_queue_head_t server;
	atomic64_t asked;
};

/* A fault among those that wait, and the page it waits for. */
struct virtax_waiting {
	struct wait_queue_entry entry;
	u64 index;
};

/* The pages laid, which a wake-up is for; none for a wake-up of every fault. */
struct virtax_laid {
	u64 first;
	u64 count;
};

void *virtax_waits_new(void)
{
	struct virtax_waits *waits = kzalloc(sizeof(*waits), GFP_KERNEL);

	if (!waits)
		return NULL;
	init_waitqueue_head(&waits->faults);
	init_waitqueue_head(&waits->server);
	return waits;
}

void virtax_waits_free(struct virtax_waits *waits)
{
	kfree(waits);
}

static int virtax_waits_wake(struct wait_queue_entry *entry, unsigned int mode, int flags, void *key)
{
	const struct virtax_waiting *waiting = container_of(entry, struct virtax_waiting, entry);
	const struct virtax_laid *laid = key;

	if (laid && waiting->index - laid->first >= laid->count)
		return 0;
	return autoremove_wake_function(entry, mode, flags, key);
}

/* The `count` pages from `first` on are laid: the faults that wait for one of them go on. */
void virtax_waits_laid(struct virtax_waits *waits, u64 first, u64 count)
{
	struct virtax_laid laid = { .first = first, .count = count };

	if (wq_has_sleeper(&waits->faults))
		__wake_up(&waits->faults, TASK_NORMAL, 0, &laid);
}

/* Every fault that waits looks again, and asks again for what is still not there. */
void virtax_waits_again(struct virtax_waits *waits)
{
	if (wq_has_sleeper(&waits->faults))
		wake_up_all(&waits->faults);
}

void virtax_waits_asked(struct virtax_waits *waits)
{
	atomic64_inc_return(&waits->asked);
	if (wq_has_sleeper(&waits->server))
		wake_up_all(&waits->server);
}

/*
 * One wait of a fault for the page at `index` of `layer`, for a second at
 * most: 0 when it is to look for the page, and to ask for it again if it is
 * not there, as a server that took the asking may have gone away with it.
 * Else the fault is to end and be tried again by whoever made it:
 *  - a task that is killed;
 *  - a task with a signal, where the fault may be interrupted. KVM then lets
 *    a processor's thread go, so that its machine can be paused while it
 *    waits for a page (on x86; on arm64 it does not ask for that). A copy of
 *    the kernel's own cannot let go, and comes straight back with its signal
 *    still there: it waits a little each time, so as not to spin;
 *  - a kernel thread, every so often: no signal reaches one, and the process
 *    it faults for may be gone (virtax_fault_abandoned).
 */
int virtax_waits_wait(struct virtax_waits *waits, void *layer, u64 index, bool interruptible)
{
	struct virtax_waiting waiting = { .index = index };
	unsigned int state = TASK_KILLABLE;
	bool ends = false;
	long left = HZ;

	if (current->flags & PF_KTHREAD) {
		state = TASK_IDLE;
		left = HZ / 10;
		ends = true;
	} else if (interruptible && signal_pending(current)) {
		left = msecs_to_jiffies(4);
		ends = true;
	} else if (interruptible) {
		state = TASK_INTERRUPTIBLE;
	}
	init_wait_func(&waiting.entry, virtax_waits_wake);
	prepare_to_wait(&waits->faults, &waiting.entry, state);
	/* Among the others by now, so that the page is seen here or its laying wakes this. */
	if (!virtax_coming_there(layer, index) && !signal_pending_state(state, current))
		left = schedule_timeout(left);
	finish_wait(&waits->faults, &waiting.entry);
	if (virtax_coming_there(layer, index))
		return 0;
	return signal_pending_state(state, current) || (ends && !left);
}

u64 virtax_waits_asks(struct virtax_waits *waits)
{
	return atomic64_read_acquire(&waits->asked);
}

/* The server's wait, for at most `ms`, until something is asked for after `seen`. */
int virtax_waits_serve(struct virtax_waits *waits, u64 seen, u64 ms)
{
	long left = wait_event_interruptible_timeout(waits->server, virtax_waits_asks(waits) != seen,
						     msecs_to_jiffies(min_t(u64, ms, 60000)));

	/* Waited for again once a signal is dealt with, where its handler lets it. */
	return left < 0 ? -ERESTARTSYS : 0;
}
