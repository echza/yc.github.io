// SPDX-License-Identifier: GPL-2.0
/*
 * bsitf - firmware access for winflash-gtk
 *
 * Linux counterpart of ASUS's bsitf64.sys plus the part of ATK0100.sys that
 * WinFlash uses. It offers three things:
 *   - one page below 4 GiB, shared with the firmware;
 *   - calls to the BIOS update methods of the ASUS WMI interface;
 *   - reads of the BIOS ROM window and the F-segment.
 *
 * The Windows driver let any process read all physical memory. This one checks
 * the address, the method and the caller's privileges.
 */
#include <linux/acpi.h>
#include <linux/capability.h>
#include <linux/fs.h>
#include <linux/gfp.h>
#include <linux/io.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/security.h>
#include <linux/uaccess.h>

#define ASUS_WMI_GUID "97845ED0-4E6D-11DE-8A39-0800200C9A66"
#define ROM_WINDOW (64u << 20)

struct bsitf_call { __u32 method, arg, result; };
struct bsitf_read { __u32 phys, len; __u64 user; };

#define BSITF_GET_PAGE _IOR('B', 1, __u32)
#define BSITF_CALL _IOWR('B', 2, struct bsitf_call)
#define BSITF_READ _IOW('B', 3, struct bsitf_read)

static unsigned long page;
static DEFINE_MUTEX(lock);
static bool busy;

static bool method_allowed(u32 m)
{
	static const char names[][5] = { "SFUN", "ECSR", "FLSH", "FINI", "FERS", "FWRI",
					 "FWRP", "FIME", "FREC", "FCPW", "FCPP" };
	int i;

	for (i = 0; i < ARRAY_SIZE(names); i++)
		if (m == (names[i][0] | names[i][1] << 8 | names[i][2] << 16 |
			  (u32)names[i][3] << 24))
			return true;
	return false;
}

static int do_call(struct bsitf_call *c)
{
	/* asus-wmi passes at least three dwords; some firmware expects that. */
	u32 args[3] = { c->arg, 0, 0 };
	struct acpi_buffer in = { sizeof(args), args };
	struct acpi_buffer out = { ACPI_ALLOCATE_BUFFER, NULL };
	union acpi_object *obj;
	acpi_status status;
	int ret = 0;

	if (!method_allowed(c->method))
		return -EPERM;
	/* Never let the firmware use a page other than ours. */
	if (c->method == ('F' | 'I' << 8 | 'N' << 16 | 'I' << 24) &&
	    c->arg != (u32)virt_to_phys((void *)page))
		return -EINVAL;

	status = wmi_evaluate_method(ASUS_WMI_GUID, 0, c->method, &in, &out);
	if (ACPI_FAILURE(status))
		return -EIO;
	obj = out.pointer;
	if (obj && obj->type == ACPI_TYPE_INTEGER)
		c->result = (u32)obj->integer.value;
	else
		ret = -ENOMSG;
	kfree(obj);
	return ret;
}

static int do_read(const struct bsitf_read *r)
{
	u64 end = (u64)r->phys + r->len;
	bool rom = r->phys >= 0u - ROM_WINDOW && end <= 1ull << 32;
	bool fseg = r->phys >= 0xf0000 && end <= 0x100000;
	void __iomem *p;
	void *bounce;
	u32 done, n;
	int ret = 0;

	if (!r->len || !(rom || fseg))
		return -EINVAL;
	bounce = (void *)__get_free_page(GFP_KERNEL);
	if (!bounce)
		return -ENOMEM;
	for (done = 0; done < r->len && !ret; done += n) {
		u32 at = r->phys + done;

		n = min_t(u32, r->len - done, PAGE_SIZE - offset_in_page(at));
		/* ioremap_cache: the F-segment may be described as RAM. */
		p = fseg ? ioremap_cache(at, n) : ioremap(at, n);
		if (!p) {
			ret = -EIO;
			break;
		}
		memcpy_fromio(bounce, p, n);
		iounmap(p);
		if (copy_to_user(u64_to_user_ptr(r->user + done), bounce, n))
			ret = -EFAULT;
		cond_resched();
	}
	free_page((unsigned long)bounce);
	return ret;
}

static long bsitf_ioctl(struct file *f, unsigned int cmd, unsigned long arg)
{
	void __user *u = (void __user *)arg;
	struct bsitf_call c;
	struct bsitf_read r;
	u32 phys;
	int ret;

	switch (cmd) {
	case BSITF_GET_PAGE:
		phys = virt_to_phys((void *)page);
		return copy_to_user(u, &phys, sizeof(phys)) ? -EFAULT : 0;
	case BSITF_CALL:
		if (copy_from_user(&c, u, sizeof(c)))
			return -EFAULT;
		mutex_lock(&lock);
		ret = do_call(&c);
		mutex_unlock(&lock);
		if (!ret && copy_to_user(u, &c, sizeof(c)))
			ret = -EFAULT;
		return ret;
	case BSITF_READ:
		if (copy_from_user(&r, u, sizeof(r)))
			return -EFAULT;
		return do_read(&r);
	}
	return -ENOTTY;
}

static int bsitf_mmap(struct file *f, struct vm_area_struct *vma)
{
	if (vma->vm_pgoff || vma->vm_end - vma->vm_start != PAGE_SIZE)
		return -EINVAL;
	return vm_insert_page(vma, vma->vm_start, virt_to_page((void *)page));
}

static int bsitf_open(struct inode *i, struct file *f)
{
	int ret = 0;

	if (!capable(CAP_SYS_RAWIO))
		return -EPERM;
	/* Same policy as /dev/mem when the kernel is locked down. */
	ret = security_locked_down(LOCKDOWN_DEV_MEM);
	if (ret)
		return ret;
	mutex_lock(&lock);
	if (busy)
		ret = -EBUSY;
	else
		busy = true;
	mutex_unlock(&lock);
	return ret;
}

static int bsitf_release(struct inode *i, struct file *f)
{
	mutex_lock(&lock);
	busy = false;
	mutex_unlock(&lock);
	return 0;
}

static const struct file_operations fops = {
	.owner = THIS_MODULE,
	.open = bsitf_open,
	.release = bsitf_release,
	.unlocked_ioctl = bsitf_ioctl,
	.mmap = bsitf_mmap,
};

static struct miscdevice dev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "bsitf",
	.fops = &fops,
	.mode = 0600,
};

static int __init bsitf_init(void)
{
	int ret;

	BUILD_BUG_ON(PAGE_SIZE != 0x1000);
	if (!wmi_has_guid(ASUS_WMI_GUID))
		return -ENODEV;
	page = __get_free_page(GFP_KERNEL | GFP_DMA32 | __GFP_ZERO);
	if (!page)
		return -ENOMEM;
	ret = misc_register(&dev);
	if (ret)
		free_page(page);
	return ret;
}

static void __exit bsitf_exit(void)
{
	misc_deregister(&dev);
	free_page(page);
}

module_init(bsitf_init);
module_exit(bsitf_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("ASUS BIOS update interface for winflash-gtk");
