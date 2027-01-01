//! Which mentions have the same name.

use std::collections::{HashMap, HashSet};

use super::mentions::{Mention, Name};
use super::written::Site;

type NameKey<'a> = (usize, &'a Name);

/// What changes with the text at the cursor.
#[derive(Debug, Default)]
pub(super) struct Connected<'a> {
    pub(super) names: Vec<&'a Name>,
    pub(super) sites: Vec<&'a Site>,
    /// The names that change only if an uncertain site has the name.
    pub(super) uncertain_names: Vec<&'a Name>,
    pub(super) uncertain_sites: Vec<&'a Site>,
}

struct Graph<'a> {
    mentions: &'a [Mention],
    by_name: HashMap<NameKey<'a>, Vec<usize>>,
    by_site: HashMap<&'a Site, Vec<usize>>,
    seen_sites: HashSet<&'a Site>,
    seen_names: HashSet<NameKey<'a>>,
}

/// The mentions that change together with the text at `start`: a place joins the names that it
/// has in all launches, and a name joins its places.
pub(super) fn connected<'a>(mentions: &'a [Mention], start: &'a Site) -> Connected<'a> {
    let mut graph = Graph {
        mentions,
        by_name: HashMap::new(),
        by_site: HashMap::new(),
        seen_sites: HashSet::from([start]),
        seen_names: HashSet::new(),
    };
    for (index, mention) in mentions.iter().enumerate() {
        let site = graph.by_site.entry(&mention.site).or_default();
        site.push(index);
        if let Some(name) = &mention.name {
            let name = graph.by_name.entry((mention.app, name)).or_default();
            name.push(index);
        }
    }
    let (names, mut sites) = graph.reach(vec![start], true);
    sites.push(start);

    // An uncertain text does not join its names: it can have only one of them.
    let mut uncertain = Vec::new();
    for name in graph.seen_names.clone() {
        let mentions = graph.by_name[&name].iter().map(|index| &mentions[*index]);
        uncertain.extend(mentions.filter(|it| !it.is_certain).map(|it| &it.site));
    }
    let known = graph.seen_sites.iter().copied();
    let mut pending: Vec<&Site> = known.filter(|site| is_symbol(site)).collect();
    pending.extend(uncertain.iter().copied().filter(|site| is_symbol(site)));
    let (uncertain_names, found) = graph.reach(pending, false);
    uncertain.extend(found);
    let certain: HashSet<&Site> = sites.iter().copied().collect();
    uncertain.retain(|site| !certain.contains(site));
    Connected {
        names,
        sites,
        uncertain_names,
        uncertain_sites: uncertain,
    }
}

fn is_symbol(site: &Site) -> bool {
    matches!(site, Site::Symbol(_))
}

impl<'a> Graph<'a> {
    /// Follow the names of the sites `pending`. With `is_certain`, it follows only certain
    /// mentions.
    fn reach(
        &mut self,
        mut pending: Vec<&'a Site>,
        is_certain: bool,
    ) -> (Vec<&'a Name>, Vec<&'a Site>) {
        let mentions = self.mentions;
        let (mut names, mut sites) = (Vec::new(), Vec::new());
        while let Some(site) = pending.pop() {
            for index in self.by_site.get(site).into_iter().flatten() {
                let mention = &mentions[*index];
                let is_followed = mention.is_certain || !is_certain && is_symbol(site);
                let Some(name) = mention.name.as_ref().filter(|_| is_followed) else {
                    continue;
                };
                let key = (mention.app, name);
                if !self.seen_names.insert(key) {
                    continue;
                }
                names.push(name);
                for index in &self.by_name[&key] {
                    let Mention {
                        site,
                        is_certain: is_known,
                        ..
                    } = &mentions[*index];
                    if is_certain && !is_known {
                        continue;
                    }
                    sites.push(site);
                    // The same message can be about other names.
                    let is_place = matches!(
                        site,
                        Site::Text { .. }
                            | Site::Directory(_)
                            | Site::File(_)
                            | Site::Link(..)
                            | Site::Symbol(_)
                    );
                    if is_place && (*is_known || is_symbol(site)) && self.seen_sites.insert(site) {
                        pending.push(site);
                    }
                }
            }
        }
        (names, sites)
    }
}
