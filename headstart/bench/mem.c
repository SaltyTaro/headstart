// A machine's memory with contents that can be checked, and what reading it costs.
//
//   mem serve MIB       fills MIB MiB, every word made from its place, and answers on the socket /tmp/mem
//   mem ask check       reads every page, on all processors: how many are not as written, and how long it took
//   mem ask touch N     reads N pages at random places, one after another: how long each took
//   mem ask set N       reads the same N pages every time, one after another: how long all of them took
//   mem ask write N     writes N pages at random places anew, one after another; a check then wants the new contents
//
// Each answer is one line of JSON.
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096ul
#define WORDS (PAGE / 8)
#define AT "/tmp/mem"

static uint64_t *memory;
// How many times each page was written since the first, which its contents depend on.
static uint32_t *age;
static uint64_t pages;

static uint64_t mixed(uint64_t x)
{
	x += 0x9e3779b97f4a7c15ull;
	x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ull;
	x = (x ^ (x >> 27)) * 0x94d049bb133111ebull;
	return x ^ (x >> 31);
}

// What the words of a page are made from.
static uint64_t seed_of(uint64_t page)
{
	return mixed(page ^ (uint64_t)age[page] << 40);
}

// How many times pages were written since the first, all of them together: whoever counted along sees whether all of the
// memory is an older one, which would look right by itself.
static uint64_t rewritten(void)
{
	uint64_t all = 0;
	for (uint64_t page = 0; page < pages; page++)
		all += age[page];
	return all;
}

static double now(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec + t.tv_nsec / 1e9;
}

struct part {
	pthread_t thread;
	uint64_t from, to, wrong, first_wrong;
	int fill;
};

static void *worked(void *argument)
{
	struct part *part = argument;
	part->first_wrong = ~0ull;
	for (uint64_t page = part->from; page < part->to; page++) {
		volatile uint64_t *at = memory + page * WORDS;
		uint64_t word = seed_of(page), bad = 0;
		for (uint64_t i = 0; i < WORDS; i++) {
			word = word * 6364136223846793005ull + 1442695040888963407ull;
			if (part->fill)
				at[i] = word;
			else
				bad |= at[i] ^ word;
		}
		if (bad) {
			part->wrong++;
			if (part->first_wrong == ~0ull)
				part->first_wrong = page;
		}
	}
	return NULL;
}

static uint64_t everywhere(int fill, uint64_t *first)
{
	long many = sysconf(_SC_NPROCESSORS_ONLN);
	struct part *parts = calloc(many, sizeof(*parts));
	uint64_t wrong = 0;
	*first = ~0ull;
	for (long i = 0; i < many; i++) {
		parts[i].from = pages * i / many;
		parts[i].to = pages * (i + 1) / many;
		parts[i].fill = fill;
		pthread_create(&parts[i].thread, NULL, worked, &parts[i]);
	}
	for (long i = 0; i < many; i++) {
		pthread_join(parts[i].thread, NULL);
		wrong += parts[i].wrong;
		if (parts[i].first_wrong < *first)
			*first = parts[i].first_wrong;
	}
	free(parts);
	return wrong;
}

static int by_size(const void *a, const void *b)
{
	double x = *(const double *)a, y = *(const double *)b;
	return x < y ? -1 : x > y;
}

// The first word of the page, checked: whether it is as written.
static int right(uint64_t page)
{
	volatile uint64_t *at = memory + page * WORDS;
	return *at == seed_of(page) * 6364136223846793005ull + 1442695040888963407ull;
}

static void answer(char *asked, FILE *out)
{
	uint64_t many = 0, wrong = 0, first;
	double began = now();
	if (!strcmp(asked, "check")) {
		wrong = everywhere(0, &first);
		fprintf(out, "{\"pages\":%lu,\"wrong\":%lu,\"rewritten\":%lu,\"seconds\":%.3f", pages, wrong, rewritten(), now() - began);
		if (wrong)
			fprintf(out, ",\"first_wrong\":%lu", first);
		fprintf(out, "}\n");
	} else if (sscanf(asked, "touch %lu", &many) == 1 && many) {
		double *took = malloc(many * sizeof(double));
		uint64_t seed = (uint64_t)(now() * 1e9);
		for (uint64_t i = 0; i < many; i++) {
			uint64_t page = mixed(seed + i) % pages;
			double at = now();
			wrong += !right(page);
			took[i] = now() - at;
		}
		double all = now() - began;
		qsort(took, many, sizeof(double), by_size);
		fprintf(out, "{\"touched\":%lu,\"wrong\":%lu,\"seconds\":%.4f,\"p50_us\":%.1f,\"p90_us\":%.1f,\"p99_us\":%.1f,\"max_us\":%.1f}\n", many, wrong, all, took[many / 2] * 1e6, took[many * 9 / 10] * 1e6, took[many * 99 / 100] * 1e6, took[many - 1] * 1e6);
		free(took);
	} else if (sscanf(asked, "set %lu", &many) == 1 && many) {
		for (uint64_t i = 0; i < many; i++)
			wrong += !right(mixed(i * 2 + 1) % pages);
		fprintf(out, "{\"set\":%lu,\"wrong\":%lu,\"seconds\":%.4f}\n", many, wrong, now() - began);
	} else if (sscanf(asked, "write %lu", &many) == 1 && many) {
		uint64_t seed = (uint64_t)(now() * 1e9);
		for (uint64_t i = 0; i < many; i++) {
			uint64_t page = mixed(seed + i) % pages;
			volatile uint64_t *at = memory + page * WORDS;
			wrong += !right(page);
			age[page]++;
			uint64_t word = seed_of(page);
			for (uint64_t n = 0; n < WORDS; n++) {
				word = word * 6364136223846793005ull + 1442695040888963407ull;
				at[n] = word;
			}
		}
		fprintf(out, "{\"written\":%lu,\"wrong\":%lu,\"rewritten\":%lu,\"seconds\":%.4f}\n", many, wrong, rewritten(), now() - began);
	} else {
		fprintf(out, "{\"error\":\"asked for %s\"}\n", asked);
	}
	fflush(out);
}

static int socket_at(int serve)
{
	struct sockaddr_un at = { .sun_family = AF_UNIX, .sun_path = AT };
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	if (serve) {
		unlink(AT);
		if (bind(s, (void *)&at, sizeof(at)) || listen(s, 16))
			return -1;
	} else if (connect(s, (void *)&at, sizeof(at))) {
		return -1;
	}
	return s;
}

int main(int count, char **said)
{
	uint64_t first;
	char line[256];
	if (count == 3 && !strcmp(said[1], "serve")) {
		pages = strtoull(said[2], NULL, 10) * 256;
		memory = mmap(NULL, pages * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
		age = mmap(NULL, pages * sizeof(*age), PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
		if (memory == MAP_FAILED || age == MAP_FAILED)
			return perror("mem"), 1;
		madvise(memory, pages * PAGE, MADV_NOHUGEPAGE);
		// Whoever asked may be gone before the answer is.
		signal(SIGPIPE, SIG_IGN);
		double began = now();
		everywhere(1, &first);
		fprintf(stderr, "filled %lu pages in %.2f s\n", pages, now() - began);
		int serving = socket_at(1);
		if (serving < 0)
			return perror(AT), 1;
		for (;;) {
			int one = accept(serving, NULL, NULL);
			FILE *talk = one < 0 ? NULL : fdopen(one, "r+");
			if (!talk)
				continue;
			if (fgets(line, sizeof(line), talk)) {
				line[strcspn(line, "\n")] = 0;
				answer(line, talk);
			}
			fclose(talk);
		}
	}
	if (count >= 3 && !strcmp(said[1], "ask")) {
		int s = socket_at(0);
		FILE *talk = s < 0 ? NULL : fdopen(s, "r+");
		if (!talk)
			return perror(AT), 1;
		fprintf(talk, "%s%s%s\n", said[2], count > 3 ? " " : "", count > 3 ? said[3] : "");
		fflush(talk);
		if (!fgets(line, sizeof(line), talk))
			return 1;
		fputs(line, stdout);
		return strstr(line, "\"wrong\":0") ? 0 : 1;
	}
	fprintf(stderr, "usage: mem serve MIB | mem ask check | touch N | set N | write N\n");
	return 2;
}
