#include <linux/highmem.h>
#include <linux/rwsem.h>
#include <linux/slab.h>
#include <linux/uaccess.h>

#include "abi.h"
#include "virtax.h"

struct virtax_handle {
	void *layer;
	bool incoming;
	bool finished;
	struct rw_semaphore finishing;
};

static int virtax_storage_device_open(struct inode *inode, struct file *file)
{
	file->private_data = NULL;
	return 0;
}

static int virtax_storage_release(struct inode *inode, struct file *file)
{
	struct virtax_handle *handle = file->private_data;

	if (handle) {
		virtax_storage_close(handle->layer, handle->incoming);
		kfree(handle);
	}
	return 0;
}

static long virtax_storage_bind(struct file *file, unsigned long argument, bool incoming)
{
	struct virtax_handle *handle;
	struct virtax_open open;
	void *layer;
	u64 size;
	int answer;

	if (copy_from_user(&open, (void __user *)argument, sizeof(open)))
		return -EFAULT;
	if (READ_ONCE(file->private_data))
		return -EBUSY;
	handle = kzalloc(sizeof(*handle), GFP_KERNEL);
	if (!handle)
		return -ENOMEM;
	answer = virtax_storage_open(open.layer, incoming, open.partly, &layer, &size);
	if (answer < 0) {
		kfree(handle);
		return answer;
	}
	if (answer > 0) {
		kfree(handle);
		open.failure = answer;
		return copy_to_user((void __user *)argument, &open, sizeof(open)) ? -EFAULT : 0;
	}
	handle->layer = layer;
	handle->incoming = incoming;
	init_rwsem(&handle->finishing);
	if (cmpxchg(&file->private_data, NULL, handle)) {
		virtax_storage_close(layer, incoming);
		kfree(handle);
		return -EBUSY;
	}
	open.size = size;
	open.failure = 0;
	return copy_to_user((void __user *)argument, &open, sizeof(open)) ? -EFAULT : 0;
}

/* The runs of pages told ahead are copied from the caller this many at a time. */
#define VIRTAX_RUNS_AT_ONCE (PAGE_SIZE / sizeof(struct virtax_run))
/* The most asked-for pages one call takes. */
#define VIRTAX_WANTED_AT_ONCE 256

static long virtax_storage_tell(struct virtax_handle *handle, unsigned long argument)
{
	struct virtax_expect expect;
	struct virtax_run *runs;
	void *coming;
	u64 end = 0;
	u64 done;
	long answer = 0;

	if (copy_from_user(&expect, (void __user *)argument, sizeof(expect)))
		return -EFAULT;
	runs = kmalloc_array(VIRTAX_RUNS_AT_ONCE, sizeof(*runs), GFP_KERNEL);
	if (!runs)
		return -ENOMEM;
	/* Taken over by the layer, or given back, below. */
	coming = virtax_coming_new(handle->layer);
	if (!coming) {
		kfree(runs);
		return -ENOMEM;
	}
	for (done = 0; done < expect.count && !answer; done += VIRTAX_RUNS_AT_ONCE) {
		u64 many = min_t(u64, expect.count - done, VIRTAX_RUNS_AT_ONCE);

		if (copy_from_user(runs, (struct virtax_run __user *)(uintptr_t)expect.runs + done, many * sizeof(*runs)))
			answer = -EFAULT;
		else
			answer = virtax_coming_tell(coming, runs, many, &end);
		cond_resched();
	}
	kfree(runs);
	if (answer) {
		virtax_coming_free(coming);
		return answer;
	}
	/* With no write under way: what the layer has is counted, and stays as it is from then on. */
	down_write(&handle->finishing);
	answer = handle->finished ? -EPERM : virtax_storage_expect(handle->layer, coming);
	up_write(&handle->finishing);
	if (answer)
		virtax_coming_free(coming);
	return answer;
}

static long virtax_storage_take_wanted(struct virtax_handle *handle, unsigned long argument)
{
	struct virtax_wanted wanted;
	u64 *pages;
	long answer;

	if (copy_from_user(&wanted, (void __user *)argument, sizeof(wanted)))
		return -EFAULT;
	wanted.capacity = min_t(u64, wanted.capacity, VIRTAX_WANTED_AT_ONCE);
	if (!wanted.capacity)
		return -EINVAL;
	pages = kmalloc_array(wanted.capacity, sizeof(*pages), GFP_KERNEL);
	if (!pages)
		return -ENOMEM;
	answer = virtax_storage_wanted(handle->layer, pages, wanted.capacity, wanted.wait_ms, &wanted.count);
	if (!answer && (copy_to_user((void __user *)(uintptr_t)wanted.pages, pages, wanted.count * sizeof(*pages)) ||
			copy_to_user((void __user *)argument, &wanted, sizeof(wanted))))
		answer = -EFAULT;
	kfree(pages);
	return answer;
}

static long virtax_storage_unlocked_ioctl(struct file *file, unsigned int command, unsigned long argument)
{
	struct virtax_handle *handle = READ_ONCE(file->private_data);
	struct virtax_runs runs;
	struct virtax_has has;
	long answer;

	switch (command) {
	case VIRTAX_STORAGE_OUTGOING:
		return virtax_storage_bind(file, argument, false);
	case VIRTAX_STORAGE_INCOMING:
		return virtax_storage_bind(file, argument, true);
	case VIRTAX_STORAGE_PAGES:
		if (!handle)
			return -EINVAL;
		if (copy_from_user(&runs, (void __user *)argument, sizeof(runs)))
			return -EFAULT;
		answer = virtax_storage_runs(handle->layer, runs.runs, runs.capacity, &runs.count);
		if ((answer == 0 || answer == -ENOSPC) &&
		    copy_to_user((void __user *)argument, &runs, sizeof(runs)))
			return -EFAULT;
		return answer;
	case VIRTAX_STORAGE_FINISH:
		if (!handle || !handle->incoming)
			return -EINVAL;
		down_write(&handle->finishing);
		answer = virtax_storage_finish(handle->layer);
		if (!answer)
			handle->finished = true;
		up_write(&handle->finishing);
		return answer;
	case VIRTAX_STORAGE_EXPECT:
		if (!handle || !handle->incoming)
			return -EINVAL;
		return virtax_storage_tell(handle, argument);
	case VIRTAX_STORAGE_WANTED:
		if (!handle || !handle->incoming)
			return -EINVAL;
		return virtax_storage_take_wanted(handle, argument);
	case VIRTAX_STORAGE_HAS:
		if (!handle || handle->incoming)
			return -EINVAL;
		if (copy_from_user(&has, (void __user *)argument, sizeof(has)))
			return -EFAULT;
		virtax_storage_has(handle->layer, has.first, &has.has, &has.unsaid);
		return copy_to_user((void __user *)argument, &has, sizeof(has)) ? -EFAULT : 0;
	default:
		return -ENOTTY;
	}
}

/*
 * Reads the layer's pages a run (64 pages) at a time, so that pages put
 * away in consecutive slots are read from the file in one read each run
 * (virtax_storage_pages), not one page at a time.
 */
static ssize_t virtax_storage_read(struct file *file, char __user *to, size_t count, loff_t *position)
{
	struct virtax_handle *handle = READ_ONCE(file->private_data);
	struct {
		struct page *bounces[VIRTAX_RUN_PAGES];
		struct page *pages[VIRTAX_RUN_PAGES];
	} *run;
	struct page **bounces;
	struct page **pages;
	size_t done = 0;
	ssize_t failed = 0;
	u32 made = 0;
	u32 at;

	if (!handle || handle->incoming || *position < 0)
		return -EINVAL;
	run = kzalloc(sizeof(*run), GFP_KERNEL);
	if (!run)
		return -ENOMEM;
	bounces = run->bounces;
	pages = run->pages;
	while (done < count && !failed) {
		u64 first = (*position + done) >> PAGE_SHIFT;
		u64 last = (*position + count - 1) >> PAGE_SHIFT;
		u32 many = min_t(u64, last - first + 1, VIRTAX_RUN_PAGES);

		for (; made < many; made++) {
			bounces[made] = alloc_page(GFP_KERNEL);
			if (!bounces[made]) {
				failed = -ENOMEM;
				break;
			}
		}
		if (failed)
			break;
		virtax_storage_pages(handle->layer, first, many, bounces, pages);
		for (at = 0; at < many && done < count; at++) {
			u64 here = *position + done;
			size_t offset = here & (PAGE_SIZE - 1);
			size_t length = min_t(size_t, PAGE_SIZE - offset, count - done);
			void *address;
			unsigned long left;

			if (!pages[at]) {
				failed = virtax_storage_lacks(handle->layer, first + at);
				break;
			}
			address = kmap_local_page(pages[at]);
			left = copy_to_user(to + done, address + offset, length);
			kunmap_local(address);
			if (left) {
				failed = -EFAULT;
				break;
			}
			done += length;
		}
		cond_resched();
	}
	for (at = 0; at < made; at++)
		__free_page(bounces[at]);
	kfree(run);
	*position += done;
	return done ? done : failed;
}

/*
 * The most pages one write lays into its layer at once: a write of the pool's
 * pieces (1 MiB) is one pass.
 */
#define VIRTAX_LAID_AT_ONCE 256

struct virtax_laying {
	struct page *pages[VIRTAX_LAID_AT_ONCE];
	bool fresh[VIRTAX_LAID_AT_ONCE];
};

/*
 * Copies the caller's bytes into pages outside any lock of the layer, a run
 * at a time, then lays the run's new pages into the layer in one pass (each
 * page laid once, every other freed), instead of laying page after page. The
 * bytes of a page that stays as it is (NULL from virtax_storage_ready) are
 * passed over.
 */
static ssize_t virtax_storage_write(struct file *file, const char __user *from, size_t count, loff_t *position)
{
	struct virtax_handle *handle = READ_ONCE(file->private_data);
	struct virtax_laying *run;
	size_t done = 0;
	ssize_t failed = 0;

	if (!handle || !handle->incoming || *position < 0)
		return -EINVAL;
	run = kmalloc(sizeof(*run), GFP_KERNEL);
	if (!run)
		return -ENOMEM;
	down_read(&handle->finishing);
	if (handle->finished) {
		up_read(&handle->finishing);
		kfree(run);
		return -EPERM;
	}
	if (virtax_storage_told(handle->layer) && ((*position | count) & (PAGE_SIZE - 1))) {
		up_read(&handle->finishing);
		kfree(run);
		return -EINVAL;
	}
	while (done < count) {
		u64 at = *position + done;
		u64 offset = at & (PAGE_SIZE - 1);
		u64 wanted = min_t(u64, VIRTAX_LAID_AT_ONCE, DIV_ROUND_UP(offset + count - done, PAGE_SIZE));
		u64 ready = 0;
		u64 copied = 0;
		u64 bytes;
		u64 laid = 0;
		u64 page;
		int answer = virtax_storage_ready(handle->layer, at >> PAGE_SHIFT, wanted, run->pages, run->fresh,
						  &ready);

		if (answer) {
			failed = answer == -ENOSPC ? -EFBIG : answer;
			break;
		}
		bytes = min_t(u64, count - done, ready * PAGE_SIZE - offset);
		while (copied < bytes) {
			u64 within = (offset + copied) & (PAGE_SIZE - 1);
			u64 length = min_t(u64, PAGE_SIZE - within, bytes - copied);
			struct page *into = run->pages[(offset + copied) >> PAGE_SHIFT];
			unsigned long left;
			void *address;

			if (!into) {
				copied += length;
				continue;
			}
			address = kmap_local_page(into);
			left = copy_from_user(address + within, from + done + copied, length);
			kunmap_local(address);
			if (left) {
				failed = -EFAULT;
				break;
			}
			copied += length;
		}
		/* Only pages whose bytes are all copied are laid. */
		if (copied < bytes)
			bytes = ((offset + copied) & PAGE_MASK) > offset ? ((offset + copied) & PAGE_MASK) - offset : 0;
		answer = virtax_storage_lay(handle->layer, at >> PAGE_SHIFT, bytes ? DIV_ROUND_UP(offset + bytes, PAGE_SIZE) : 0,
					    run->pages, run->fresh, offset, bytes, &laid);
		for (page = 0; page < ready; page++) {
			if (run->fresh[page])
				put_page(run->pages[page]);
		}
		if (answer) {
			failed = answer;
			bytes = laid * PAGE_SIZE > offset ? min_t(u64, bytes, laid * PAGE_SIZE - offset) : 0;
		}
		done += bytes;
		if (failed)
			break;
		cond_resched();
	}
	up_read(&handle->finishing);
	kfree(run);
	*position += done;
	return done ? done : failed;
}

static const struct file_operations virtax_storage_operations = {
	.owner = THIS_MODULE,
	.open = virtax_storage_device_open,
	.release = virtax_storage_release,
	.unlocked_ioctl = virtax_storage_unlocked_ioctl,
	.read = virtax_storage_read,
	.write = virtax_storage_write,
};

struct miscdevice virtax_storage_device = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "virtax-storage",
	.fops = &virtax_storage_operations,
	.mode = 0600,
};
