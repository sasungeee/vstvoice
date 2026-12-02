#include <fcntl.h>
#include <gelf.h>
#include <limits.h>
#include <string.h>
#include <unistd.h>

static Elf *open_shared_object(const char *path, int *fd) {
    if (elf_version(EV_CURRENT) == EV_NONE)
        return NULL;
    *fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (*fd < 0)
        return NULL;
    Elf *elf = elf_begin(*fd, ELF_C_READ, NULL);
    GElf_Ehdr header;
    if (elf && gelf_getehdr(elf, &header) && header.e_type == ET_DYN)
        return elf;
    if (elf)
        elf_end(elf);
    close(*fd);
    return NULL;
}

/* Bridge wrappers retain their ELF soname even when copied under a plugin's name. */
int vstvoice_is_wine_bridge(const char *path) {
    int fd;
    Elf *elf = open_shared_object(path, &fd);
    if (!elf)
        return 0;
    int bridge = 0;
    Elf_Scn *section = NULL;
    while (!bridge && (section = elf_nextscn(elf, section))) {
        GElf_Shdr dynamic;
        if (!gelf_getshdr(section, &dynamic) || dynamic.sh_type != SHT_DYNAMIC ||
            !dynamic.sh_entsize)
            continue;
        Elf_Data *data = elf_getdata(section, NULL);
        if (!data)
            continue;
        size_t count = data->d_size / dynamic.sh_entsize;
        for (size_t index = 0; index < count && index <= INT_MAX; ++index) {
            GElf_Dyn tag;
            if (!gelf_getdyn(data, (int)index, &tag) || tag.d_tag == DT_NULL)
                break;
            if (tag.d_tag != DT_SONAME)
                continue;
            const char *name = elf_strptr(elf, dynamic.sh_link, tag.d_un.d_val);
            bridge = name && (!strncmp(name, "libyabridge-", sizeof("libyabridge-") - 1) ||
                              !strncmp(name, "libvstbridge-", sizeof("libvstbridge-") - 1));
            break;
        }
    }
    elf_end(elf);
    close(fd);
    return bridge;
}

/* Return the entry exported by this file without running library initializers. */
int vstvoice_vst2_entry(const char *path) {
    int fd;
    Elf *elf = open_shared_object(path, &fd);
    if (!elf)
        return 0;
    int entry = 0;

    Elf_Scn *section = NULL;
    while ((section = elf_nextscn(elf, section))) {
        GElf_Shdr symbols;
        if (!gelf_getshdr(section, &symbols) || symbols.sh_type != SHT_DYNSYM ||
            !symbols.sh_entsize)
            continue;
        Elf_Data *data = NULL;
        while ((data = elf_getdata(section, data))) {
            size_t count = data->d_size / symbols.sh_entsize;
            for (size_t index = 0; index < count && index <= INT_MAX; ++index) {
                GElf_Sym symbol;
                if (!gelf_getsym(data, (int)index, &symbol) || symbol.st_shndx == SHN_UNDEF)
                    continue;
                unsigned int binding = GELF_ST_BIND(symbol.st_info);
                unsigned int visibility = GELF_ST_VISIBILITY(symbol.st_other);
                if ((binding != STB_GLOBAL && binding != STB_WEAK) ||
                    (visibility != STV_DEFAULT && visibility != STV_PROTECTED) ||
                    GELF_ST_TYPE(symbol.st_info) != STT_FUNC)
                    continue;
                const char *name = elf_strptr(elf, symbols.sh_link, symbol.st_name);
                if (name && !strcmp(name, "VSTPluginMain")) {
                    entry = 1;
                    goto done;
                }
                if (name && !strcmp(name, "main"))
                    entry = 2;
            }
        }
    }

done:
    elf_end(elf);
    close(fd);
    return entry;
}
