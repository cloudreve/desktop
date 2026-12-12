import os

app_path = defines["app"]
app_name = os.path.basename(app_path)

format = "UDZO"
files = [app_path]
symlinks = {"Applications": "/Applications"}

badge_icon = defines.get("icon")
if badge_icon and os.path.exists(badge_icon):
    icon = badge_icon

background = defines["background"]

window_rect = ((200, 200), (660, 400))
default_view = "icon-view"
show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False

arrange_by = None
grid_offset = (0, 0)
grid_spacing = 100
scroll_position = (0, 0)
label_pos = "bottom"
text_size = 13
icon_size = 128

icon_locations = {
    app_name: (180, 180),
    "Applications": (480, 180),
}
