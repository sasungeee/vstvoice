#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xcomposite.h>
#include <X11/extensions/Xdamage.h>
#include <X11/extensions/Xrender.h>
#include <stdint.h>
/* The GTK X11 API is required for plugin embedding. */
#define GDK_DISABLE_DEPRECATION_WARNINGS
#include <gdk/x11/gdkx.h>

typedef struct {
    GdkSurface *surface;
    Display *display;
    Window clip, parent, candidate, client;
    Window child, preview, hover, grab;
    Pixmap pixmap;
    Picture source_picture, preview_picture;
    Damage damage;
    int damage_event;
    Atom xembed, xembed_info;
    gulong events;
    unsigned child_width, child_height;
    unsigned width, height, source_width, source_height, buttons;
    gboolean visible, geometry_dirty, redraw_pending, redirected;
} EditorWindow;

enum {
    EMBEDDED_NOTIFY = 0,
    WINDOW_ACTIVATE = 1,
    REQUEST_FOCUS = 3,
    FOCUS_IN = 4,
    FOCUS_OUT = 5,
};

static void send_xembed(EditorWindow *editor, long message, long data) {
    XEvent event = {0};
    event.xclient.type = ClientMessage;
    event.xclient.window = editor->client;
    event.xclient.message_type = editor->xembed;
    event.xclient.format = 32;
    event.xclient.data.l[0] = CurrentTime;
    event.xclient.data.l[1] = message;
    event.xclient.data.l[3] = data;
    XSendEvent(editor->display, editor->client, False, NoEventMask, &event);
}

static void select_events(EditorWindow *editor, Window window, long mask) {
    XWindowAttributes attributes;
    if (XGetWindowAttributes(editor->display, window, &attributes))
        XSelectInput(editor->display, window, attributes.your_event_mask | mask);
}

static void check_xembed(EditorWindow *editor, Window candidate) {
    Atom type;
    int format;
    unsigned long length, remaining;
    unsigned char *data = NULL;
    if (XGetWindowProperty(editor->display, candidate, editor->xembed_info, 0, 2,
                          False, editor->xembed_info, &type, &format, &length,
                          &remaining, &data) == Success &&
        type == editor->xembed_info && format == 32 && length == 2) {
        if (editor->client != candidate) {
            editor->client = candidate;
            select_events(editor, candidate, PropertyChangeMask | FocusChangeMask);
            send_xembed(editor, EMBEDDED_NOTIFY, editor->parent);
        }
        const unsigned long *info = (const unsigned long *)data;
        if (info[1] & 1)
            XMapWindow(editor->display, candidate);
        else
            XUnmapWindow(editor->display, candidate);
    }
    if (data)
        XFree(data);
}

static void release_picture(EditorWindow *editor) {
    if (editor->source_picture)
        XRenderFreePicture(editor->display, editor->source_picture);
    if (editor->pixmap)
        XFreePixmap(editor->display, editor->pixmap);
    editor->source_picture = None;
    editor->pixmap = None;
}

static void stop_projection(EditorWindow *editor, gboolean surface_alive) {
    if (editor->damage)
        XDamageDestroy(editor->display, editor->damage);
    editor->damage = None;
    release_picture(editor);
    if (editor->preview_picture)
        XRenderFreePicture(editor->display, editor->preview_picture);
    if (surface_alive) {
        if (editor->preview)
            XDestroyWindow(editor->display, editor->preview);
        if (editor->redirected)
            XCompositeUnredirectWindow(editor->display, editor->parent, CompositeRedirectManual);
    }
    editor->preview_picture = None;
    editor->preview = editor->hover = editor->grab = None;
    editor->buttons = 0;
    editor->redirected = FALSE;
}

static gboolean start_projection(EditorWindow *editor) {
    Display *display = editor->display;
    int event, error, major, minor;
    if (!XCompositeQueryExtension(display, &event, &error) ||
        !XCompositeQueryVersion(display, &major, &minor) || (major == 0 && minor < 2) ||
        !XRenderQueryExtension(display, &event, &error))
        return FALSE;
    XWindowAttributes attributes;
    if (!XGetWindowAttributes(display, editor->parent, &attributes))
        return FALSE;
    XRenderPictFormat *format = XRenderFindVisualFormat(display, attributes.visual);
    if (!format)
        return FALSE;
    XCompositeRedirectWindow(display, editor->parent, CompositeRedirectManual);
    editor->redirected = TRUE;
    XSetWindowAttributes preview = { .colormap = attributes.colormap };
    editor->preview = XCreateWindow(display, editor->clip, 0, 0, 1, 1, 0,
                                   attributes.depth, InputOutput, attributes.visual,
                                   CWColormap | CWBorderPixel | CWBackPixel, &preview);
    XSelectInput(display, editor->preview, ExposureMask | ButtonPressMask | ButtonReleaseMask |
                 PointerMotionMask | EnterWindowMask | LeaveWindowMask);
    editor->preview_picture = XRenderCreatePicture(display, editor->preview, format, 0, NULL);
    if (XDamageQueryExtension(display, &editor->damage_event, &error) &&
        XDamageQueryVersion(display, &major, &minor)) {
        editor->damage_event += XDamageNotify;
        editor->damage = XDamageCreate(display, editor->parent, XDamageReportNonEmpty);
    }
    XMapRaised(display, editor->preview);
    return TRUE;
}

static void redraw(EditorWindow *editor) {
    if (editor->damage)
        XDamageSubtract(editor->display, editor->damage, None, None);
    editor->redraw_pending = FALSE;
    XRenderComposite(editor->display, PictOpSrc, editor->source_picture, None,
                     editor->preview_picture, 0, 0, 0, 0, 0, 0, editor->width, editor->height);
}

static void update_projection(EditorWindow *editor) {
    Display *display = editor->display;
    XWindowAttributes attributes;
    if (!XGetWindowAttributes(display, editor->parent, &attributes))
        return;
    XRenderPictFormat *format = XRenderFindVisualFormat(display, attributes.visual);
    if (!format)
        return;
    release_picture(editor);
    editor->pixmap = XCompositeNameWindowPixmap(display, editor->parent);
    editor->source_picture = XRenderCreatePicture(display, editor->pixmap, format, 0, NULL);
    XTransform transform = { .matrix = {
        { XDoubleToFixed((double)editor->source_width / editor->width), 0, 0 },
        { 0, XDoubleToFixed((double)editor->source_height / editor->height), 0 },
        { 0, 0, XDoubleToFixed(1) },
    }};
    XRenderSetPictureTransform(display, editor->source_picture, &transform);
    XRenderSetPictureFilter(display, editor->source_picture, FilterBilinear, NULL, 0);
    XResizeWindow(display, editor->preview, editor->width, editor->height);
    redraw(editor);
}

static Window pointer_target(EditorWindow *editor, int x, int y, long mask) {
    Display *display = editor->display;
    Window target = editor->child, receiver = target;
    while (target) {
        XWindowAttributes attributes;
        if (!XGetWindowAttributes(display, target, &attributes))
            break;
        if (attributes.all_event_masks & mask)
            receiver = target;
        else if (attributes.do_not_propagate_mask & mask)
            receiver = None;
        int local_x, local_y;
        Window next = None;
        XTranslateCoordinates(display, editor->parent, target, x, y, &local_x, &local_y, &next);
        target = next;
    }
    return receiver;
}

static void forward_crossing(EditorWindow *editor, const XButtonEvent *position,
                             Window target, int type, int x, int y) {
    if (!target)
        return;
    XEvent event = {0};
    event.xcrossing.type = type;
    event.xcrossing.window = target;
    event.xcrossing.root = position->root;
    event.xcrossing.x_root = position->x_root;
    event.xcrossing.y_root = position->y_root;
    event.xcrossing.time = position->time;
    event.xcrossing.state = position->state;
    event.xcrossing.mode = NotifyNormal;
    event.xcrossing.detail = NotifyNonlinear;
    event.xcrossing.same_screen = True;
    Window child;
    if (XTranslateCoordinates(editor->display, editor->parent, target, x, y,
                              &event.xcrossing.x, &event.xcrossing.y, &child))
        XSendEvent(editor->display, target, False,
                   type == EnterNotify ? EnterWindowMask : LeaveWindowMask, &event);
}

static void forward_pointer(EditorWindow *editor, XEvent *original) {
    int type = original->type;
    XButtonEvent position;
    long mask;
    if (type == MotionNotify) {
        const XMotionEvent *motion = &original->xmotion;
        position = (XButtonEvent){
            .root = motion->root, .time = motion->time, .x = motion->x, .y = motion->y,
            .state = motion->state, .same_screen = motion->same_screen,
        };
        mask = PointerMotionMask;
        if (position.state & Button1Mask) mask |= Button1MotionMask;
        if (position.state & Button2Mask) mask |= Button2MotionMask;
        if (position.state & Button3Mask) mask |= Button3MotionMask;
        if (position.state & Button4Mask) mask |= Button4MotionMask;
        if (position.state & Button5Mask) mask |= Button5MotionMask;
        if (editor->buttons) mask |= ButtonMotionMask;
    } else if (type == ButtonPress || type == ButtonRelease) {
        position = original->xbutton;
        mask = type == ButtonPress ? ButtonPressMask : ButtonReleaseMask;
    } else {
        const XCrossingEvent *crossing = &original->xcrossing;
        position = (XButtonEvent){
            .root = crossing->root, .time = crossing->time, .x = crossing->x, .y = crossing->y,
            .state = crossing->state, .same_screen = crossing->same_screen,
        };
        mask = EnterWindowMask | LeaveWindowMask;
    }
    int x = (int)((int64_t)position.x * editor->source_width / editor->width);
    int y = (int)((int64_t)position.y * editor->source_height / editor->height);
    Window child;
    XTranslateCoordinates(editor->display, editor->parent, position.root, x, y,
                          &position.x_root, &position.y_root, &child);
    if (!editor->grab) {
        Window hover = type == LeaveNotify ? None :
            pointer_target(editor, x, y, EnterWindowMask | LeaveWindowMask);
        if (hover != editor->hover) {
            forward_crossing(editor, &position, editor->hover, LeaveNotify, x, y);
            forward_crossing(editor, &position, hover, EnterNotify, x, y);
            editor->hover = hover;
        }
    }
    if (type == EnterNotify || type == LeaveNotify)
        return;

    Window target = editor->grab ? editor->grab : pointer_target(editor, x, y, mask);
    unsigned button = position.button > 0 && position.button <= 32 ?
        1u << (position.button - 1) : 0;
    if (type == ButtonPress && target) {
        if (!editor->buttons && position.button <= 3)
            XSetInputFocus(editor->display, target, RevertToParent, position.time);
        editor->buttons |= button;
        editor->grab = target;
    } else if (type == ButtonRelease) {
        editor->buttons &= ~button;
        if (!editor->buttons)
            editor->grab = None;
    }
    if (!target ||
        !XTranslateCoordinates(editor->display, editor->parent, target, x, y,
                               &position.x, &position.y, &child))
        return;
    XEvent event = {0};
    if (type == MotionNotify) {
        event.xmotion = (XMotionEvent){
            .type = type, .window = target, .root = position.root, .subwindow = child,
            .time = position.time, .x = position.x, .y = position.y,
            .x_root = position.x_root, .y_root = position.y_root, .state = position.state,
            .same_screen = position.same_screen,
        };
    } else {
        event.xbutton = position;
        event.xbutton.window = target;
        event.xbutton.subwindow = child;
    }
    XSendEvent(editor->display, target, False, mask, &event);
}

static gboolean xevent(GdkDisplay *display, XEvent *event, EditorWindow *editor) {
    if (editor->damage && event->type == editor->damage_event &&
        ((XDamageNotifyEvent *)event)->damage == editor->damage) {
        editor->redraw_pending = TRUE;
        return TRUE;
    }
    if (editor->preview && event->xany.window == editor->preview &&
        editor->visible && editor->width && editor->height) {
        switch (event->type) {
        case Expose:
            editor->redraw_pending = TRUE;
            return TRUE;
        case ButtonPress:
        case ButtonRelease:
        case MotionNotify:
        case EnterNotify:
        case LeaveNotify:
            gdk_x11_display_error_trap_push(display);
            forward_pointer(editor, event);
            gdk_x11_display_error_trap_pop_ignored(display);
            return TRUE;
        default:
            break;
        }
    }
    switch (event->type) {
    case ConfigureNotify:
    case CreateNotify:
    case DestroyNotify:
    case MapNotify:
    case ReparentNotify:
    case UnmapNotify:
        if (event->xany.window == editor->parent)
            editor->geometry_dirty = TRUE;
        break;
    default:
        break;
    }
    Window candidate = None;
    if (event->type == CreateNotify && event->xcreatewindow.parent == editor->parent) {
        candidate = event->xcreatewindow.window;
    } else if (event->type == ReparentNotify && event->xreparent.parent == editor->parent) {
        candidate = event->xreparent.window;
    } else if (event->type == MapNotify && event->xmap.event == editor->parent) {
        candidate = event->xmap.window;
    }
    if (candidate) {
        if (editor->candidate == candidate)
            return FALSE;
        gdk_x11_display_error_trap_push(display);
        editor->candidate = candidate;
        select_events(editor, candidate, PropertyChangeMask);
        check_xembed(editor, candidate);
        gdk_x11_display_error_trap_pop_ignored(display);
    } else if (event->type == PropertyNotify && event->xproperty.atom == editor->xembed_info &&
               (event->xproperty.window == editor->candidate || event->xproperty.window == editor->client)) {
        gdk_x11_display_error_trap_push(display);
        check_xembed(editor, event->xproperty.window);
        gdk_x11_display_error_trap_pop_ignored(display);
    } else if (editor->client && event->xany.window == editor->client &&
               (event->type == FocusIn || event->type == FocusOut)) {
        gdk_x11_display_error_trap_push(display);
        if (event->type == FocusIn)
            send_xembed(editor, WINDOW_ACTIVATE, 0);
        send_xembed(editor, event->type == FocusIn ? FOCUS_IN : FOCUS_OUT, 0);
        gdk_x11_display_error_trap_pop_ignored(display);
    } else if (editor->client && editor->visible && event->type == ClientMessage &&
               event->xclient.window == editor->parent && event->xclient.format == 32 &&
               event->xclient.message_type == editor->xembed &&
               event->xclient.data.l[1] == REQUEST_FOCUS) {
        gdk_x11_display_error_trap_push(display);
        XSetInputFocus(editor->display, editor->client, RevertToParent, event->xclient.data.l[0]);
        gdk_x11_display_error_trap_pop_ignored(display);
        return TRUE;
    }
    if (event->type == DestroyNotify && event->xdestroywindow.window == editor->client)
        editor->client = None;
    if (event->type == DestroyNotify && event->xdestroywindow.window == editor->candidate)
        editor->candidate = None;
    return FALSE;
}

EditorWindow *vstvoice_x11_editor_new(GdkSurface *surface, int *error) {
    if (!GDK_IS_X11_SURFACE(surface)) {
        *error = -1;
        return NULL;
    }
    if (gdk_surface_is_destroyed(surface)) {
        *error = -2;
        return NULL;
    }
    GdkDisplay *gdk_display = gdk_surface_get_display(surface);
    Display *display = gdk_x11_display_get_xdisplay(gdk_display);
    Screen *screen = gdk_x11_display_get_xscreen(gdk_display);
    gdk_x11_display_error_trap_push(gdk_display);
    Window clip = XCreateSimpleWindow(display, gdk_x11_surface_get_xid(surface),
                                      0, 0, 1, 1, 0, 0, 0);
    // Use the screen's regular visual/colormap for clients that inherit them. GTK's
    // toplevel may instead use an ARGB visual for client-side window decorations.
    XSetWindowAttributes attributes = { .colormap = DefaultColormapOfScreen(screen) };
    Window parent = XCreateWindow(display, clip, 0, 0, 1, 1, 0,
                                  DefaultDepthOfScreen(screen), InputOutput,
                                  DefaultVisualOfScreen(screen), CWColormap | CWBorderPixel,
                                  &attributes);
    XSetWindowBackgroundPixmap(display, clip, None);
    XSetWindowBackgroundPixmap(display, parent, None);
    XSelectInput(display, parent, SubstructureNotifyMask);
    XMapWindow(display, parent);
    *error = gdk_x11_display_error_trap_pop(gdk_display);
    if (*error) {
        gdk_x11_display_error_trap_push(gdk_display);
        XDestroyWindow(display, clip);
        gdk_x11_display_error_trap_pop_ignored(gdk_display);
        return NULL;
    }

    EditorWindow *editor = g_new0(EditorWindow, 1);
    editor->surface = g_object_ref(surface);
    editor->display = display;
    editor->clip = clip;
    editor->parent = parent;
    editor->geometry_dirty = TRUE;
    editor->xembed = XInternAtom(display, "_XEMBED", False);
    editor->xembed_info = XInternAtom(display, "_XEMBED_INFO", False);
    editor->events = g_signal_connect(gdk_display, "xevent", G_CALLBACK(xevent), editor);
    return editor;
}

void *vstvoice_x11_editor_display(EditorWindow *editor) {
    return editor->display;
}

unsigned long vstvoice_x11_editor_parent(EditorWindow *editor) {
    return editor->parent;
}

int vstvoice_x11_editor_place(EditorWindow *editor, int x, int y, unsigned width,
                              unsigned height, unsigned source_width, unsigned source_height,
                              gboolean visible) {
    if (gdk_surface_is_destroyed(editor->surface))
        return -2;
    GdkDisplay *display = gdk_surface_get_display(editor->surface);
    gdk_x11_display_error_trap_push(display);
    if (!visible && editor->visible)
        XUnmapWindow(editor->display, editor->clip);
    gboolean projected = visible && source_width && source_height;
    if (!projected && editor->redirected)
        stop_projection(editor, TRUE);
    if (width && height) {
        XMoveResizeWindow(editor->display, editor->clip, x, y, width, height);
        XResizeWindow(editor->display, editor->parent,
                      projected ? source_width : width, projected ? source_height : height);
        editor->geometry_dirty = TRUE;
    }
    if (visible && !editor->visible)
        XMapWindow(editor->display, editor->clip);
    editor->visible = visible;
    editor->width = width;
    editor->height = height;
    editor->source_width = source_width;
    editor->source_height = source_height;
    if (projected) {
        if (!editor->redirected && !start_projection(editor)) {
            gdk_x11_display_error_trap_pop_ignored(display);
            return -3;
        }
        update_projection(editor);
    }
    // Finish mapping the parent before the plugin calls XCreateWindow on its connection.
    return gdk_x11_display_error_trap_pop(display);
}

void vstvoice_x11_editor_redraw(EditorWindow *editor) {
    if (!editor->source_picture || (editor->damage && !editor->redraw_pending) ||
        gdk_surface_is_destroyed(editor->surface))
        return;
    GdkDisplay *display = gdk_surface_get_display(editor->surface);
    gdk_x11_display_error_trap_push(display);
    redraw(editor);
    gdk_x11_display_error_trap_pop_ignored(display);
    XFlush(editor->display);
}

void vstvoice_x11_editor_restore_host_focus(EditorWindow *editor, unsigned timestamp) {
    if (gdk_surface_is_destroyed(editor->surface))
        return;
    GdkDisplay *gdk_display = gdk_surface_get_display(editor->surface);
    Display *display = editor->display;
    Window host = gdk_x11_surface_get_xid(editor->surface);
    Window focus;
    int revert;
    gdk_x11_display_error_trap_push(gdk_display);
    XGetInputFocus(display, &focus, &revert);
    while (focus != None && focus != PointerRoot && focus != host) {
        if (focus == editor->parent) {
            XSetInputFocus(display, host, RevertToParent, timestamp);
            break;
        }
        Window root, parent, *children = NULL;
        unsigned count;
        if (!XQueryTree(display, focus, &root, &parent, &children, &count))
            break;
        if (children)
            XFree(children);
        focus = parent;
    }
    gdk_x11_display_error_trap_pop_ignored(gdk_display);
}

gboolean vstvoice_x11_editor_child_size(EditorWindow *editor, unsigned *width, unsigned *height) {
    if (!editor->geometry_dirty) {
        *width = editor->child_width;
        *height = editor->child_height;
        return *width && *height;
    }
    editor->geometry_dirty = FALSE;
    editor->child = None;
    editor->child_width = editor->child_height = 0;
    GdkDisplay *display = gdk_surface_get_display(editor->surface);
    Window root, parent, *children = NULL;
    unsigned count = 0;
    gboolean mapped = FALSE;
    gdk_x11_display_error_trap_push(display);
    if (XQueryTree(editor->display, editor->parent, &root, &parent, &children, &count)) {
        for (unsigned i = count; i > 0; i--) {
            XWindowAttributes attributes;
            if (XGetWindowAttributes(editor->display, children[i - 1], &attributes) &&
                attributes.class == InputOutput && attributes.map_state != IsUnmapped) {
                editor->child = children[i - 1];
                editor->child_width = *width = attributes.width;
                editor->child_height = *height = attributes.height;
                mapped = TRUE;
                break;
            }
        }
    }
    if (children)
        XFree(children);
    gdk_x11_display_error_trap_pop_ignored(display);
    return mapped;
}

void vstvoice_x11_editor_free(EditorWindow *editor) {
    GdkDisplay *display = gdk_surface_get_display(editor->surface);
    g_signal_handler_disconnect(display, editor->events);
    gboolean surface_alive = !gdk_surface_is_destroyed(editor->surface);
    gdk_x11_display_error_trap_push(display);
    stop_projection(editor, surface_alive);
    if (surface_alive)
        XDestroyWindow(editor->display, editor->clip);
    gdk_x11_display_error_trap_pop_ignored(display);
    XFlush(editor->display);
    g_object_unref(editor->surface);
    g_free(editor);
}

void vstvoice_x11_mark_dialog(GdkSurface *surface) {
    if (!GDK_IS_X11_SURFACE(surface))
        return;
    Display *display = gdk_x11_display_get_xdisplay(gdk_surface_get_display(surface));
    Atom property = XInternAtom(display, "_NET_WM_WINDOW_TYPE", False);
    Atom dialog = XInternAtom(display, "_NET_WM_WINDOW_TYPE_DIALOG", False);
    XChangeProperty(display, gdk_x11_surface_get_xid(surface), property, XA_ATOM, 32,
                    PropModeReplace, (const unsigned char *)&dialog, 1);
}

void vstvoice_x11_center_dialog(GdkSurface *dialog, GdkSurface *parent) {
    if (!GDK_IS_X11_SURFACE(dialog) || !GDK_IS_X11_SURFACE(parent) ||
        gdk_surface_is_destroyed(dialog) || gdk_surface_is_destroyed(parent))
        return;
    GdkDisplay *gdk_display = gdk_surface_get_display(dialog);
    if (gdk_display != gdk_surface_get_display(parent))
        return;
    Display *display = gdk_x11_display_get_xdisplay(gdk_display);
    Window dialog_window = gdk_x11_surface_get_xid(dialog);
    Window parent_window = gdk_x11_surface_get_xid(parent);
    int x, y;
    Window child;
    XWindowAttributes parent_attrs, dialog_attrs;
    gdk_x11_display_error_trap_push(gdk_display);
    if (XGetWindowAttributes(display, parent_window, &parent_attrs) &&
        XGetWindowAttributes(display, dialog_window, &dialog_attrs) &&
        XTranslateCoordinates(display, parent_window, parent_attrs.root, 0, 0, &x, &y, &child)) {
        x += (parent_attrs.width - dialog_attrs.width) / 2;
        y += (parent_attrs.height - dialog_attrs.height) / 2;
        XMoveWindow(display, dialog_window,
                    CLAMP(x, 0, MAX(0, WidthOfScreen(parent_attrs.screen) - dialog_attrs.width)),
                    CLAMP(y, 0, MAX(0, HeightOfScreen(parent_attrs.screen) - dialog_attrs.height)));
    }
    gdk_x11_display_error_trap_pop_ignored(gdk_display);
    XFlush(display);
}
