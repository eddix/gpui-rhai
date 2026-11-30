// The gpui-rhai Gallery: the component catalog and the acceptance application of
// docs/design/composition.md. It is assembled from patterns/app_shell and the L2
// layouts. Audit findings stay visible, including authored palette risks.

import "patterns/app_shell" as app_shell;
import "layouts/region" as region;
import "components/tree" as tree;
import "components/input" as input;
import "components/toggle_group" as toggle_group;
import "components/select" as select;
import "components/button" as button;
import "components/icon_button" as icon_button;
import "components/command_dialog" as command_dialog;
import "components/code_viewer" as code_viewer;
import "components/dialog" as dialog;
import "components/split_pane" as split_pane;
import "gallery/pages/foundations" as foundations;
import "gallery/pages/markers" as markers;
import "gallery/pages/fields" as fields;
import "gallery/pages/lists" as lists;
import "gallery/pages/browsers" as browsers;
import "gallery/pages/inputs_and_choices" as inputs_and_choices;
import "gallery/pages/navigation" as navigation_pages;
import "gallery/pages/temporal" as temporal;
import "gallery/pages/scrolling" as scrolling;
import "gallery/pages/markdown" as markdown_pages;
import "gallery/pages/messaging" as messaging;
import "gallery/pages/overlays" as overlays;
import "gallery/pages/containers" as containers;
import "gallery/pages/display" as display;
import "gallery/pages/interaction" as interaction;
import "gallery/pages/composition" as composition;
import "gallery/pages/scenes" as scenes;
import "gallery/pages/effects" as effects;
import "gallery/pages/charts" as chart_pages;

fn state_schema() {
    #{ fields: #{
        page: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "button" } },
        density: #{ schema: #{ type: "string", allowed: ["comfortable", "compact"] },
            "default": #{ type: "string", value: "comfortable" } },
        scale: #{ schema: #{ type: "string", allowed: ["100", "110", "125", "150", "175", "200"] },
            "default": #{ type: "string", value: "100" } },
        locale: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "en" } },
        audit: #{ schema: #{ type: "integer", min: -1 }, "default": #{ type: "integer", value: -1 } },
        audit_report: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "The Host has not published an audit yet." } },
        audit_open: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } },
        palette_open: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } },
        palette_query: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "" } },
        palette_active: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "" } },
        locale_open: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } },
        theme_open: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } },
        titlebar_inset: #{ schema: #{ type: "integer" }, "default": #{ type: "integer", value: 0 } },
        nav_active: #{ schema: #{ type: "optional", value: #{ type: "string" } }, "default": #{ type: "null" } },
        nav_open: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } },
        nav_filter: #{ schema: #{ type: "string" }, "default": #{ type: "string", value: "" } },
        values: #{ schema: #{ type: "map", values: #{ type: "ui_value" } }, "default": #{ type: "map", value: #{} } },
    } }
}

// The Host replaces this map with the launch selection (page, density, locale) and, when
// the window has no platform title bar, the room its window buttons need. The launch
// theme is the Host's primary theme.
fn launch() { #{ page: "button", density: "comfortable", locale: "en", titlebar_inset: 0, extended_rendering: false } }

fn init(ctx) {
    let start = launch();
    ctx.set_state("page", start.page);
    ctx.set_state("density", start.density);
    ctx.set_state("titlebar_inset", start.titlebar_inset);
    if start.locale != "en" {
        ctx.set_state("locale", start.locale);
        ctx.set_locale(start.locale);
    }
    ctx.register_action("gallery.palette", Fn("open_palette"));
    ctx.register_action("gallery.toggle_source", Fn("toggle_source"));
    ctx.register_action("gallery.toggle_density", Fn("toggle_density"));
    ctx.register_action("gallery.toggle_design", Fn("toggle_design"));
    ctx.register_action("gallery.toggle_mode", Fn("toggle_mode"));
    ctx.register_action("gallery.browse_pages", Fn("open_navigation"));
    ctx.register_action("gallery.go", Fn("go_to"));
    ctx.register_action("gallery.set_density", Fn("set_density_action"));
    ctx.register_action("gallery.set_design", Fn("set_design_action"));
    ctx.register_action("gallery.set_scale", Fn("set_scale_action"));
    ctx.register_action("gallery.audit", Fn("set_audit"));
}

// ---- handlers -------------------------------------------------------------------------

fn noop(ctx, payload) {}
fn gallery_composer_submit(ctx, value) { inputs_and_choices::composer_send(ctx, value); }
fn gallery_composer_stop(ctx, payload) { inputs_and_choices::composer_stop(ctx, payload); }
fn gallery_inspect_region(value, ctx, payload) { inputs_and_choices::inspect_region(value, ctx, payload); }
fn set_value(key, ctx, value) {
    let values = ctx.get_state("values");
    values[key] = value;
    ctx.set_state("values", values);
}
fn catalog_use(ctx,selected){
    let values=ctx.get_state("values");values["catalog.draft"]=selected.text;values["catalog.used"]=selected.id;
    ctx.set_state("values",values);
}
fn catalog_toggle(ctx,proposal){
    let values=ctx.get_state("values");
    if proposal.id=="archive/7"{
        values["catalog.connection_note"]="Host declined the archive request.";
    }else{
        let current=if "catalog.connections" in values{values["catalog.connections"]}else{["notes/7"]};
        let retained=[];for id in current{if id!=proposal.id{retained.push(id);}}
        if proposal.connected{retained.push(proposal.id);}
        values["catalog.connections"]=retained;
        values["catalog.connection_note"]="Host accepted the integration change.";
    }
    ctx.set_state("values",values);
}
fn gallery_react(ctx,value){
    let values=ctx.get_state("values");
    let reactions=if "conversation.reactions" in values{values["conversation.reactions"]}else{#{}};
    reactions[value.id]=value;set_value("conversation.reactions",ctx,reactions);
}
fn gallery_regenerate(ctx,version){
    let values=ctx.get_state("values");
    let n=if "conversation.versions" in values{values["conversation.versions"]}else{2};
    if n<1000{
        values["conversation.versions"]=n+1;values["conversation.version"]=n;
        ctx.set_state("values",values);
    }
}
fn gallery_speak(ctx,request){set_value("conversation.speaking",ctx,request.playing);}
fn gallery_feedback(ctx,feedback){set_value("conversation.feedback",ctx,if feedback.reason!=(){"Feedback received"}
    else if feedback.kind==(){"Vote removed"}else if feedback.kind=="up"{"Upvote recorded"}else{"Downvote recorded"});}
fn chart_select(ctx, payload) { set_value("charts.selection",ctx,[payload.datum_key]); }
fn chart_brush(ctx, payload) { set_value("charts.selection",ctx,payload.keys); }
fn set_checked(key, ctx, payload) { set_value(key, ctx, payload.checked); }
// Store a fixed value under `key`, ignoring the event payload (button presses).
fn put_value(key, value, ctx, payload) { set_value(key, ctx, value); }
// Remove the item whose `id` is the payload from the list under `key` (Toast dismissals).
fn remove_item(key, ctx, id) {
    let values = ctx.get_state("values");
    let kept = [];
    if key in values { for item in values[key] { if item.id != id { kept.push(item); } } }
    values[key] = kept;
    ctx.set_state("values", values);
}
// Not `index_of`: an entry function wins over the built-in string method of the
// same arity inside imported modules, which would break Command's fuzzy search.
fn order_position(values, key) {
    for index in 0..values.len { if values[index] == key { return index; } }
    -1
}
// Sortable reorder: move the source next to its anchor in the stored order.
fn reorder(key, ctx, value) {
    let values = ctx.get_state("values");
    if !(key in values) { return; }
    let order = values[key];
    let source = order_position(order, value.source_key);
    if source < 0 { return; }
    let moved = order.remove(source);
    let anchor = order_position(order, value.anchor_key);
    if anchor < 0 { return; }
    order.insert(if value.placement == "after" { anchor + 1 } else { anchor }, moved);
    set_value(key, ctx, order);
}
fn drop_to(key, ctx, value) { set_value(key, ctx, value.target_id); }
fn go_to(ctx, page) {
    if type_of(page) == "string" && page != "" {
        ctx.set_state("page", page);
        ctx.set_state("nav_open", false);
    }
}
fn open_palette(ctx, payload) {
    ctx.set_state("nav_open", false);
    ctx.set_state("locale_open", false);
    ctx.set_state("theme_open", false);
    ctx.set_state("palette_query", "");
    ctx.set_state("palette_open", true);
}
fn palette_open(ctx, open) { ctx.set_state("palette_open", open); }
fn palette_query(ctx, query) { ctx.set_state("palette_query", query); }
fn palette_active(ctx, value) { ctx.set_state("palette_active", value); }
fn palette_run(ctx, value) {
    if value.starts_with("page:") { go_to(ctx, value.sub_string(5)); }
    if value.starts_with("design:") { set_design_action(ctx, value.sub_string(7)); }
    if value.starts_with("scale:") { set_scale_action(ctx, value.sub_string(6)); }
    if value.starts_with("theme:") { choose_theme(ctx, value.sub_string(6)); }
    if value.starts_with("locale:") { choose_locale(ctx, value.sub_string(7)); }
    ctx.set_state("palette_open", false);
}
fn current_design(ctx) {
    let active = ctx.environment("design");
    if active == "modern" || active == "clean" { return active; }
    if ctx.theme_variant() != () && ctx.theme_token("design.name") == "clean" { "clean" } else { "modern" }
}
fn toggle_design(ctx, payload) {
    ctx.set_environment("design", if current_design(ctx) == "clean" { "modern" } else { "clean" });
}
fn set_design_action(ctx, design) {
    if design == "modern" || design == "clean" { ctx.set_environment("design", design); }
}
fn set_design(ctx, values) { if values.len > 0 { set_design_action(ctx, values[0]); } }
fn toggle_source(ctx, payload) { set_value("gallery.source_open", ctx, !source_open(ctx.get_state("values"))); }
fn source_open(values) { "gallery.source_open" in values && values["gallery.source_open"] }
fn source_resized(ctx, size) { set_value("gallery.source_size", ctx, size); }
fn toggle_density(ctx, payload) {
    ctx.set_state("density", if ctx.get_state("density") == "compact" { "comfortable" } else { "compact" });
}
fn set_density_action(ctx, density) { if density == "compact" || density == "comfortable" { ctx.set_state("density", density); } }
fn set_density(ctx, values) { if values.len > 0 { ctx.set_state("density", values[0]); } }
fn scale_steps() { ["100", "110", "125", "150", "175", "200"] }
fn set_scale_action(ctx, scale) { if scale in scale_steps() { ctx.set_state("scale", scale); } }
// Light and dark are variants of one family; families with one mode stay as they are.
fn toggle_mode(ctx, payload) {
    let current = ctx.theme_variant();
    for variant in ctx.theme_variants() {
        if variant.family == current.family && variant.mode != current.mode {
            ctx.set_theme(variant.family, variant.name);
            return;
        }
    }
}
fn choose_theme(ctx, value) {
    if value == () { return; }
    for variant in ctx.theme_variants() {
        if theme_key(variant)==value {
            if variant.family == "Modern" { ctx.set_environment("design", "modern"); }
            else if variant.family == "Clean" { ctx.set_environment("design", "clean"); }
            ctx.set_theme(variant.family,variant.name);
            return;
        }
    }
}
fn theme_key(variant) { `${variant.family.len}:${variant.family}${variant.name}` }
fn theme_open(ctx, open) { ctx.set_state("theme_open", open); }
fn choose_locale(ctx, value) {
    if value == () { return; }
    ctx.set_state("locale", value);
    ctx.set_locale(value);
}
fn locale_options() {
    [
        #{ value: "en", label: "English" },
        #{ value: "zh-CN", label: "简体中文" },
        #{ value: "ar", label: "العربية" },
    ]
}

fn gallery_locales() {
    [
        #{ value: "en", label: "English", search: "English" },
        #{ value: "zh-CN", label: "简体中文", search: "Simplified Chinese" },
        #{ value: "ar", label: "العربية", search: "Arabic" },
    ]
}
fn locale_open(ctx, open) { ctx.set_state("locale_open", open); }
fn set_audit(ctx, report) { ctx.set_state("audit", report.count); ctx.set_state("audit_report",report.report); }
fn show_audit(ctx, payload) { ctx.set_state("audit_open",true); }
fn close_audit(ctx, payload) { ctx.set_state("audit_open",false); }
fn audit_open(ctx, open) { ctx.set_state("audit_open",open); }
fn navigation_uses_drawer(class, scale) {
    class == "compact" || (class == "regular" && scale in ["150", "175", "200"])
}
fn open_navigation(ctx, payload) {
    if !navigation_uses_drawer(ctx.viewport_class(), ctx.get_state("scale")) { return; }
    ctx.set_state("palette_open", false);
    ctx.set_state("nav_active", ctx.get_state("page"));
    ctx.set_state("nav_open", true);
}
fn close_navigation(ctx, payload) { ctx.set_state("nav_open", false); }
fn nav_select(ctx, keys) {
    if keys.len > 0 && !keys[0].starts_with("group:") { go_to(ctx, keys[0]); }
}
fn nav_active(ctx, key) { ctx.set_state("nav_active", key); }
fn nav_expand(ctx, keys) { set_value("gallery.nav_expanded", ctx, keys); }
fn nav_filter_change(ctx, query) {
    ctx.set_state("nav_filter", query);
    let first = first_matching_page(query);
    if first != () { ctx.set_state("nav_active", first); }
}
fn nav_filter_submit(ctx, query) {
    let first = first_matching_page(query);
    if first != () { go_to(ctx, first); }
}
fn nav_filter_clear(ctx, payload) {
    ctx.set_state("nav_filter", "");
    ctx.set_state("nav_active", ctx.get_state("page"));
}

// ---- pages ----------------------------------------------------------------------------

// Display order in the sidebar and command palette. Every page names one
// group; its source module is independent of its navigation group.
// Pages within each group are sorted alphabetically by title.
fn groups() {
    [
        "Foundations",
        "Buttons & Badges",
        "Inputs & Forms",
        "Navigation",
        "Lists & Tables",
        "Overlays",
        "Containers",
        "Layouts",
        "Display & Status",
        "Interaction",
        "Charts & Metrics",
        "AI & Chat",
        "Agents",
        "Tools & Traces",
        "Approvals & Decisions",
        "Collaboration",
        "Workspace & Billing",
        "Scenes & Effects",
    ]
}

fn group_positions() {
    #{
        "Foundations": 0,
        "Buttons & Badges": 1,
        "Inputs & Forms": 2,
        "Navigation": 3,
        "Lists & Tables": 4,
        "Overlays": 5,
        "Containers": 6,
        "Layouts": 7,
        "Display & Status": 8,
        "Interaction": 9,
        "Charts & Metrics": 10,
        "AI & Chat": 11,
        "Agents": 12,
        "Tools & Traces": 13,
        "Approvals & Decisions": 14,
        "Collaboration": 15,
        "Workspace & Billing": 16,
        "Scenes & Effects": 17,
    }
}

fn sort_section_pages(pages) {
    let n = pages.len;
    if n <= 1 { return pages; }
    let keys = [];
    for page in pages { keys.push(page.title.to_lower()); }
    for i in 1..n {
        let item = pages[i];
        let key = keys[i];
        let id = item.id;
        let j = i;
        while j > 0 {
            let prev_key = keys[j - 1];
            if prev_key < key || (prev_key == key && pages[j - 1].id <= id) { break; }
            pages[j] = pages[j - 1];
            keys[j] = prev_key;
            j -= 1;
        }
        pages[j] = item;
        keys[j] = key;
    }
    pages
}

fn filter_terms(raw) {
    let clean = raw.to_lower();
    clean.trim();
    if clean == "" { return []; }
    let terms = [];
    for part in clean.split(" ") {
        let token = part;
        token.trim();
        if token != "" { terms.push(token); }
    }
    terms
}

fn page_matches(section_title, entry, terms) {
    if terms.len == 0 { return true; }
    let hay = `${entry.title} ${entry.id} ${section_title}`.to_lower();
    for term in terms {
        if !hay.contains(term) { return false; }
    }
    true
}

fn first_matching_page(raw) {
    let terms = filter_terms(raw);
    for section in sections() {
        for entry in section.pages {
            if page_matches(section.title, entry, terms) { return entry.id; }
        }
    }
    ()
}

// The page modules, in the order their pages join a group.
fn modules() {
    [
        #{ id: "gallery/pages/foundations", pages: foundations::pages() },
        #{ id: "gallery/pages/markers", pages: markers::pages() },
        #{ id: "gallery/pages/fields", pages: fields::pages() },
        #{ id: "gallery/pages/lists", pages: lists::pages() },
        #{ id: "gallery/pages/browsers", pages: browsers::pages() },
        #{ id: "gallery/pages/navigation", pages: navigation_pages::pages() },
        #{ id: "gallery/pages/overlays", pages: overlays::pages() },
        #{ id: "gallery/pages/containers", pages: containers::pages() },
        #{ id: "gallery/pages/scrolling", pages: scrolling::pages() },
        #{ id: "gallery/pages/display", pages: display::pages() },
        #{ id: "gallery/pages/markdown", pages: markdown_pages::pages() },
        #{ id: "gallery/pages/interaction", pages: interaction::pages() },
        #{ id: "gallery/pages/composition", pages: composition::pages() },
        #{ id: "gallery/pages/inputs_and_choices", pages: inputs_and_choices::pages() },
        #{ id: "gallery/pages/temporal", pages: temporal::pages() },
        #{ id: "gallery/pages/scenes", pages: scenes::pages() },
        #{ id: "gallery/pages/messaging", pages: messaging::pages() },
        #{ id: "gallery/pages/effects", pages: effects::pages() },
        #{ id: "gallery/pages/charts", pages: chart_pages::pages() },
    ]
}

fn sections() {
    let titles = groups();
    let positions = group_positions();
    let sections = [];
    for title in titles { sections.push(#{ title: title, pages: [] }); }
    for source in modules() {
        for page in source.pages {
            let at = if "group" in page && page.group in positions { positions[page.group] } else { -1 };
            if at < 0 { throw `Gallery page ${page.id} names no group of groups()`; }
            sections[at].pages.push(page);
        }
    }
    for index in 0..sections.len {
        sections[index].pages = sort_section_pages(sections[index].pages);
    }
    sections
}

fn build_catalog(current_page) {
    let titles = groups();
    let positions = group_positions();
    let sections = [];
    for title in titles { sections.push(#{ title: title, pages: [] }); }
    let current_title = current_page;
    let current_module = "";
    for source in modules() {
        let source_id = source.id;
        for page in source.pages {
            if page.id == current_page {
                current_title = page.title;
                current_module = source_id;
            }
            let at = if "group" in page && page.group in positions { positions[page.group] } else { -1 };
            if at < 0 { throw `Gallery page ${page.id} names no group of groups()`; }
            sections[at].pages.push(page);
        }
    }
    for index in 0..sections.len {
        sections[index].pages = sort_section_pages(sections[index].pages);
    }
    #{ sections: sections, title: current_title, module_id: current_module }
}

fn all_pages() {
    let pages = [];
    for section in sections() { for page in section.pages { pages.push(page); } }
    pages
}

fn page_title(id) {
    for source in modules() {
        for page in source.pages { if page.id == id { return page.title; } }
    }
    id
}

// The module whose source the inspector shows for a page.
fn page_module(id) {
    for source in modules() {
        for page in source.pages { if page.id == id { return source.id; } }
    }
    "gallery/pages/markers"
}

fn page_view_in_module(ctx, h, v, id, module_id) {
    if module_id == "gallery/pages/foundations" { return foundations::view(ctx, h, v, id); }
    if module_id == "gallery/pages/markers" { return markers::view(ctx, h, v, id); }
    if module_id == "gallery/pages/fields" { return fields::view(ctx, h, v, id); }
    if module_id == "gallery/pages/lists" { return lists::view(ctx, h, v, id); }
    if module_id == "gallery/pages/browsers" { return browsers::view(ctx, h, v, id); }
    if module_id == "gallery/pages/inputs_and_choices" { return inputs_and_choices::view(ctx, h, v, id); }
    if module_id == "gallery/pages/navigation" { return navigation_pages::view(ctx, h, v, id); }
    if module_id == "gallery/pages/temporal" { return temporal::view(ctx, h, v, id); }
    if module_id == "gallery/pages/scrolling" { return scrolling::view(ctx, h, v, id); }
    if module_id == "gallery/pages/markdown" { return markdown_pages::view(ctx, h, v, id); }
    if module_id == "gallery/pages/messaging" { return messaging::view(ctx, h, v, id); }
    if module_id == "gallery/pages/overlays" { return overlays::view(ctx, h, v, id); }
    if module_id == "gallery/pages/containers" { return containers::view(ctx, h, v, id); }
    if module_id == "gallery/pages/display" { return display::view(ctx, h, v, id); }
    if module_id == "gallery/pages/interaction" { return interaction::view(ctx, h, v, id); }
    if module_id == "gallery/pages/composition" { return composition::view(ctx, h, v, id); }
    if module_id == "gallery/pages/scenes" { return scenes::view(ctx, h, v, id); }
    if module_id == "gallery/pages/effects" { return effects::view(ctx, h, v, id); }
    if module_id == "gallery/pages/charts" { return chart_pages::view(ctx, h, v, id); }
    ()
}

fn page_view(ctx, h, v, id, module_id) {
    let node = if module_id != "" { page_view_in_module(ctx, h, v, id, module_id) } else { () };
    if node == () { node = foundations::view(ctx, h, v, id); }
    if node == () { node = markers::view(ctx, h, v, id); }
    if node == () { node = fields::view(ctx, h, v, id); }
    if node == () { node = lists::view(ctx, h, v, id); }
    if node == () { node = browsers::view(ctx, h, v, id); }
    if node == () { node = inputs_and_choices::view(ctx, h, v, id); }
    if node == () { node = navigation_pages::view(ctx, h, v, id); }
    if node == () { node = temporal::view(ctx, h, v, id); }
    if node == () { node = scrolling::view(ctx, h, v, id); }
    if node == () { node = markdown_pages::view(ctx, h, v, id); }
    if node == () { node = messaging::view(ctx, h, v, id); }
    if node == () { node = overlays::view(ctx, h, v, id); }
    if node == () { node = containers::view(ctx, h, v, id); }
    if node == () { node = display::view(ctx, h, v, id); }
    if node == () { node = interaction::view(ctx, h, v, id); }
    if node == () { node = composition::view(ctx, h, v, id); }
    if node == () { node = scenes::view(ctx, h, v, id); }
    if node == () { node = effects::view(ctx, h, v, id); }
    if node == () { node = chart_pages::view(ctx, h, v, id); }
    if node == () { node = markers::view(ctx, h, v, "button"); }
    node
}

// ---- shell ----------------------------------------------------------------------------

fn handlers() {
    #{ set: Fn("set_value"), put: Fn("put_value"), checked: Fn("set_checked"), reorder: Fn("reorder"), drop: Fn("drop_to"),
        remove: Fn("remove_item"), noop: Fn("noop"), navigate: Fn("go_to"),
        composer_submit: Fn("gallery_composer_submit"), composer_stop: Fn("gallery_composer_stop"),
        react:Fn("gallery_react"),regenerate:Fn("gallery_regenerate"),speak:Fn("gallery_speak"),feedback:Fn("gallery_feedback"),
        catalog_use:Fn("catalog_use"),catalog_toggle:Fn("catalog_toggle"),
        inspect_region: Fn("gallery_inspect_region"),chart_select:Fn("chart_select"),chart_brush:Fn("chart_brush") }
}

fn navigation(ctx, v, page, page_sections) {
    let raw_filter = ctx.get_state("nav_filter");
    let terms = filter_terms(raw_filter);
    let filtering = terms.len > 0;
    let items = [];
    let expanded = [];
    let visible_keys = #{};
    let first_match = ();
    for section in page_sections {
        if !filtering {
            if section.pages.len == 0 { continue; }
            let group = `group:${section.title}`;
            items.push(#{ key: group, label: section.title });
            expanded.push(group);
            visible_keys[group] = true;
            for entry in section.pages {
                items.push(#{ key: entry.id, parent: group, label: entry.title });
                visible_keys[entry.id] = true;
                if first_match == () { first_match = entry.id; }
            }
            continue;
        }
        let matched = [];
        for entry in section.pages {
            if page_matches(section.title, entry, terms) { matched.push(entry); }
        }
        if matched.len == 0 { continue; }
        let group = `group:${section.title}`;
        items.push(#{ key: group, label: section.title });
        expanded.push(group);
        visible_keys[group] = true;
        for entry in matched {
            items.push(#{ key: entry.id, parent: group, label: entry.title });
            visible_keys[entry.id] = true;
            if first_match == () { first_match = entry.id; }
        }
    }
    let filter_input = input::Input(#{ key: "gallery-nav-filter", label: "Filter components",
        value: raw_filter, placeholder: "Filter components...", appearance: "embedded", size: "sm",
        on_change: Fn("nav_filter_change"), on_submit: Fn("nav_filter_submit") });
    if raw_filter != "" {
        filter_input = filter_input.on_key_value("escape", Fn("nav_filter_clear"), ());
    }
    let filter_children = [
        filter_input.with_style(style().flex_grow().min_width(px(0)).border_bottom(px(0))),
    ];
    if raw_filter != "" {
        filter_children.push(button::Button(#{ key: "gallery-nav-filter-clear", text: "Clear",
            variant: "ghost", size: "xs", on_click: Fn("nav_filter_clear") })
            .with_style(style().flex_shrink(false)));
    }
    let filter_bar = row(filter_children)
        .with_key("gallery-nav-filter-row")
        .with_style(style().flex_row().flex_shrink(false).width(relative(1.0)).items_center()
            .min_width(px(0)).padding_end(theme_spacing("xs"))
            .border_bottom(px(1)).border_color(theme_color("border")));
    let open = if filtering { expanded } else if "gallery.nav_expanded" in v { v["gallery.nav_expanded"] } else { expanded };
    let active = ctx.get_state("nav_active");
    let current_active = if active == () { page } else { active };
    if !(current_active in visible_keys) { current_active = first_match; }
    let body_content = if items.len == 0 {
        column([text("No matching components").with_style(style().typography("caption")
            .text_color(theme_color("text_muted")).padding(theme_length("metrics.inset")))])
            .with_key("gallery-nav-empty").with_style(style().flex_grow().min_height(px(0)))
    } else {
        tree::Tree(#{ key: "gallery-nav", label: "Gallery pages", items: items, expanded: open,
            selected_keys: if page in visible_keys { [page] } else { [] },
            active_key: current_active, fill_height: true,
            on_selection_change: Fn("nav_select"), on_active_change: Fn("nav_active"),
            on_expanded_change: Fn("nav_expand") })
    };
    let nav_body = column([filter_bar, body_content])
        .with_key("gallery-nav-shell")
        .with_style(style().flex_col().flex_grow().min_width(px(0)).min_height(px(0)));
    region::Region(#{ label: "Navigation", body: nav_body, inset: false })
}

// Every control fits the title bar of a wide window. Narrower, the Density toggle gives
// way first (the palette still sets it and the status bar shows it), and
// in a compact window the theme picker too (the palette still selects any loaded theme), so the
// title stays readable and no control runs past the window's edge.
fn title_controls(ctx, class, drawer_layout) {
    let locale = select::Select(#{ key: "gallery-locale", label: "Locale", value: ctx.get_state("locale"),
        open: ctx.get_state("locale_open"), query: "", size: "sm", width: theme_length("metrics.label_column") * 0.9375,
        options: locale_options(),
        on_change: Fn("choose_locale"), on_open_change: Fn("locale_open") });
    if drawer_layout {
        let commands = icon_button::IconButton(#{ key: "gallery-palette", label: "Commands",
            icon: image_source(asset("app/icons/search")), variant: "ghost", size: "sm", action: "gallery.palette" });
        return [row([locale.with_style(style().overflow_priority(0)), commands])
            .with_key("compact-title-controls")
            .with_style(style().overflow_row().max_width(relative(1.0)).flex_shrink(true)
                .gap(theme_length("space.related")).justify_end())];
    }
    let controls = [];
    if class == "wide" {
        controls.push(toggle_group::ToggleGroup(#{ key: "gallery-design", label: "Design",
            values: [current_design(ctx)], allow_empty: false, size: "sm",
            items: [#{ value: "modern", label: "Modern" }, #{ value: "clean", label: "Clean" }],
            on_change: Fn("set_design") }));
        controls.push(toggle_group::ToggleGroup(#{ key: "gallery-density", label: "Density",
            values: [ctx.get_state("density")], allow_empty: false, size: "sm",
            items: [#{ value: "comfortable", label: "Comfortable" }, #{ value: "compact", label: "Compact" }],
            on_change: Fn("set_density") }));
    }
    let current = ctx.theme_variant();
    controls.push(select::Select(#{ key: "gallery-theme", label: "Theme", value: theme_key(current),
        open: ctx.get_state("theme_open"), query: "", size: "sm", width: theme_length("metrics.label_column") * 1.375,
        options: theme_options(ctx),
        on_change: Fn("choose_theme"), on_open_change: Fn("theme_open") }));
    controls.push(locale);
    controls.push(button::Button(#{ key: "gallery-palette", text: "Commands", variant: "ghost", size: "sm",
        action: "gallery.palette" }));
    controls
}

// One option per loaded variant; a family with several variants names the variant.
fn theme_options(ctx) {
    let variants = ctx.theme_variants();
    let family_counts = #{};
    for variant in variants {
        let fam = variant.family;
        family_counts[fam] = if fam in family_counts { family_counts[fam] + 1 } else { 1 };
    }
    let options = [];
    for variant in variants {
        let fam = variant.family;
        options.push(#{ value: theme_key(variant),
            label: if family_counts[fam] > 1 { `${fam} · ${variant.name}` } else { fam } });
    }
    options
}

fn palette_items(ctx, page_sections) {
    let items = [];
    for section in page_sections {
        for entry in section.pages {
            items.push(#{ value: `page:${entry.id}`, label: entry.title, group: section.title });
        }
    }
    items.push(#{ value: "action:design", label: "Toggle design (Modern / Clean)", group: "Gallery", action: "gallery.toggle_design" });
    items.push(#{ value: "design:modern", label: "Design: Modern", group: "Gallery" });
    items.push(#{ value: "design:clean", label: "Design: Clean", group: "Gallery" });
    items.push(#{ value: "action:density", label: "Toggle density", group: "Gallery", action: "gallery.toggle_density" });
    items.push(#{ value: "action:mode", label: "Toggle light and dark", group: "Gallery", action: "gallery.toggle_mode" });
    for step in scale_steps() {
        items.push(#{ value: `scale:${step}`, label: `Reading scale ${step}%`, group: "Gallery" });
    }
    items.push(#{ value: "action:source", label: "Toggle source", group: "Gallery", action: "gallery.toggle_source" });
    for variant in ctx.theme_variants() {
        items.push(#{ value: `theme:${theme_key(variant)}`, label: `Theme: ${theme_label(variant)}`, group: "Themes" });
    }
    for locale in gallery_locales() {
        items.push(#{ value: `locale:${locale.value}`, label: `Language: ${locale.label}`,
            keywords: [locale.search], group: "Languages" });
    }
    items
}

fn source_inspector(ctx, page, module_id) {
    let source_id = if module_id != "" { module_id } else { page_module(page) };
    let document = source_id;
    document.replace("/", ".");
    let viewer = code_viewer::CodeViewer(#{ key: "gallery-source", label: `${source_id} source`,
        file_name: `${source_id}.rhai`, language: "rhai",
        source: ctx.get_native_text_document(`gallery.source.${document}`) });
    region::Region(#{ label: "Source", title: "Source", body: viewer, bleed: true })
}

// A pane's content fills it: SplitPane's panes are boxes with no direction of their own.
fn pane_fill(node) {
    column([node]).with_style(style().flex_col().width(relative(1.0)).height(relative(1.0))
        .min_width(px(0)).min_height(px(0)))
}

// The divider shows a bar only while the pointer is on it (muted) or drags it (accent,
// longer); at rest and under keyboard focus the line and the ink bar are enough.
// The page and its source side by side. The split is always there and collapses the source
// while it is hidden, so showing the source never remounts the page.
fn main_view(ctx, h, v, page, module_id) {
    let open = source_open(v);
    split_pane::SplitPane(#{ key: "gallery-split", label: "Resize source",
        size: if "gallery.source_size" in v { v["gallery.source_size"] } else { 0.6 },
        min_start: 360.0, min_end: 240.0, end_collapsed: !open,
        start: pane_fill(page_view(ctx, h, v, page, module_id)),
        end: if open { pane_fill(source_inspector(ctx, page, module_id))
            .with_style(style().background(theme_color("surface_raised"))) } else { box([]) },
        on_resize: Fn("source_resized") })
}

fn theme_label(variant) { `${variant.family} ${variant.name}` }

fn status_items(ctx, drawer_layout) {
    let design = text(`Design ${current_design(ctx)}`);
    let density = text(`Density ${ctx.get_state("density")}`);
    let theme = text(`Theme ${theme_label(ctx.theme_variant())}`);
    let locale = text(`Locale ${ctx.get_state("locale")}`);
    let scale = ctx.get_state("scale");
    let start = [design, density, theme, locale];
    // The reading scale shows once it leaves 100%.
    if scale != "100" {
        let reading = text(`Scale ${scale}%`);
        if drawer_layout {
            // In the compact enlarged bar, every optional label disappears
            // whole instead of painting the first few letters under a clip.
            start = [row([theme.with_style(style().overflow_priority(2)),
                reading.with_style(style().overflow_priority(3)), design.with_style(style().overflow_priority(1)),
                density.with_style(style().overflow_priority(1)),
                locale.with_style(style().overflow_priority(0))]).with_key("compact-status")
                .with_style(style().overflow_row().max_width(relative(1.0))
                    .flex_shrink(true).gap(theme_spacing("md")))];
        } else {
            start.push(reading);
        }
    }
    let audit = ctx.get_state("audit");
    #{
        start: start,
        end: [text(if audit < 0 { "Audit pending" } else { `Audit ${audit} findings` })
            .with_key("audit-report-link")
            .with_style(style().text_color(theme_color("text_primary"))
                .focus(style().focus_ring(px(1),px(1),theme_color("focus_ring"))))
            .on_click(Fn("show_audit"))
            .accessibility_role("button").accessibility_label("Open audit report")
            .accessibility_value(if audit < 0 { "pending" } else { audit }),
            text("⌘K")],
    }
}

// Without a platform title bar, the Gallery's own bar moves the window and starts after
// the window buttons.
fn title_bar(ctx, subtitle, class, drawer_layout) {
    let bar = #{ title: "GPUI RHAI", subtitle: subtitle, end: title_controls(ctx, class, drawer_layout) };
    if drawer_layout {
        // Give the optional end cells a bounded lane to measure against.
        bar.part_styles = #{end: style().min_width(px(0)).overflow_hidden()};
        let edge = if ctx.text_direction() == "rtl" { 10 } else { 6 };
        let glyph = svg(`<svg viewBox='0 0 16 16' fill='none' stroke='currentColor' stroke-width='1.4'><rect x='2' y='3' width='12' height='10' rx='1.5'/><path d='M${edge} 3v10'/></svg>`);
        bar.start = [icon_button::IconButton(#{key:"gallery-browse-pages", label:"Browse pages",
            variant:"ghost", size:"sm", icon:glyph, action:"gallery.browse_pages"})
            .with_style(style().flex_shrink(false))
            .accessibility_expanded(ctx.get_state("nav_open"))];
    }
    let inset = ctx.get_state("titlebar_inset");
    if inset > 0 {
        bar.inset_start = inset;
        bar.window_drag = true;
    }
    bar
}

fn view(ctx) {
    let page = ctx.get_state("page");
    let v = ctx.get_state("values");
    v["render.extended"] = launch().extended_rendering;
    let h = handlers();
    let catalog = build_catalog(page);
    let page_sections = catalog.sections;
    let class = ctx.viewport_class();
    let drawer_layout = navigation_uses_drawer(class, ctx.get_state("scale"));
    let sidebar_mode = if !drawer_layout { "dock" } else if ctx.get_state("nav_open") { "overlay" } else { "hidden" };
    let palette_is_open = ctx.get_state("palette_open");
    let palette = command_dialog::CommandDialog(#{ key: "gallery-palette-dialog", label: "Go to",
        open: palette_is_open, query: ctx.get_state("palette_query"),
        active_value: ctx.get_state("palette_active"),
        items: if palette_is_open { palette_items(ctx, page_sections) } else { [] },
        on_open_change: Fn("palette_open"), on_query_change: Fn("palette_query"),
        on_active_change: Fn("palette_active"), on_action: Fn("palette_run") });
    let audit_is_open = ctx.get_state("audit_open");
    let audit = dialog::Dialog(#{key:"gallery-audit",open:audit_is_open,title:"Audit findings",
        width:px(760),on_open_change:Fn("audit_open"),
        content: if audit_is_open { code_viewer::CodeViewer(#{key:"audit-evidence",label:"Audit evidence",language:"text",
            source:ctx.get_state("audit_report"),height:"content",max_height:px(320),wrap:"viewport"}) } else { box([]) },
        actions:[button::Button(#{key:"close-audit",text:"Close",variant:"secondary",size:"sm",on_click:Fn("close_audit")})]});
    let shell = #{ key: "gallery", label: "gpui-rhai Gallery",
        title_bar: title_bar(ctx, catalog.title, class, drawer_layout),
        sidebar: navigation(ctx, v, page, page_sections), main: main_view(ctx, h, v, page, catalog.module_id),
        sidebar_mode: sidebar_mode, on_sidebar_dismiss: Fn("close_navigation"),
        status: status_items(ctx, drawer_layout), overlays: [palette,audit] };
    app_shell::AppShell(shell).env(#{ density: ctx.get_state("density"), scale: ctx.get_state("scale") })
}
