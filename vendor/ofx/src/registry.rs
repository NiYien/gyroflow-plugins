use action::*;
use ofx_sys::*;
use plugin::*;
use result::*;
use std::collections::HashMap;
use std::sync::OnceLock;
use types::*;

#[derive(Default)]
pub struct Registry {
	plugins: Vec<PluginDescriptor>,
	plugin_modules: HashMap<String, usize>,
}

impl Registry {
	pub fn new() -> Registry {
		Self::default()
	}

	pub fn add(
		&mut self,
		module_name: &'static str,
		name: &'static str,
		api_version: ApiVersion,
		plugin_version: PluginVersion,
		instance: Box<dyn Execute>,
		set_host: SetHost,
		main_entry: MainEntry,
	) -> usize {
		let plugin_index = self.plugins.len();

		self.plugin_modules
			.insert(module_name.to_owned(), plugin_index as usize);

		let plugin = PluginDescriptor::new(
			plugin_index,
			module_name,
			name,
			api_version,
			plugin_version,
			instance,
			set_host,
			main_entry,
		);

		self.plugins.push(plugin);
		plugin_index
	}

	pub fn count(&self) -> Int {
		self.plugins.len() as Int
	}

	pub fn get_plugin_mut(&mut self, index: usize) -> &mut PluginDescriptor {
		&mut self.plugins[index as usize]
	}

	pub fn get_plugin(&self, index: usize) -> &PluginDescriptor {
		&self.plugins[index as usize]
	}

	pub fn ofx_plugin(&'static self, index: Int) -> &'static OfxPlugin {
		&self.plugins[index as usize].ofx_plugin()
	}

	pub fn try_ofx_plugin(&self, index: Int) -> Option<&OfxPlugin> {
		if index >= 0 {
			self.plugins.get(index as usize).map(|plugin| plugin.ofx_plugin())
		} else {
			None
		}
	}

	pub fn dispatch(&self, plugin_module: &str, message: RawMessage) -> Result<Int> {
		let found_plugin = self.plugin_modules.get(plugin_module).cloned();
		if let Some(plugin_index) = found_plugin {
			let plugin = self.get_plugin(plugin_index);
			plugin.dispatch(message)
		} else {
			Err(Error::PluginNotFound)
		}
	}
}

fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
	if let Some(s) = payload.downcast_ref::<&str>() {
		(*s).to_string()
	} else if let Some(s) = payload.downcast_ref::<String>() {
		s.clone()
	} else {
		"non-string panic payload".to_string()
	}
}

pub(crate) fn catch_entry_panic<F>(plugin_module: &str, f: F) -> Int
where
	F: FnOnce() -> Result<Int>,
{
	match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
		Ok(result) => result.ok().unwrap_or(-1),
		Err(payload) => {
			error!(
				"Panic in main_entry for {}: {}",
				plugin_module,
				format_panic_payload(payload.as_ref())
			);
			eOfxStatus_Failed
		}
	}
}

pub unsafe fn set_host_for_plugin(plugin_module: &str, host: *mut OfxHost) {
	if host.is_null() {
		error!("Null OfxHost passed to set_host for {}", plugin_module);
		return;
	}
	if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
		let _ = get_registry().dispatch(plugin_module, RawMessage::SetHost { host: *host });
	})) {
		error!(
			"Panic in set_host for {}: {}",
			plugin_module,
			format_panic_payload(payload.as_ref())
		);
	}
}

static GLOBAL_REGISTRY: OnceLock<Registry> = OnceLock::new();

pub fn main_entry_for_plugin(
	plugin_module: &str,
	action: CharPtr,
	handle: VoidPtr,
	in_args: OfxPropertySetHandle,
	out_args: OfxPropertySetHandle,
) -> Int {
	catch_entry_panic(plugin_module, || {
		get_registry().dispatch(
			plugin_module,
			RawMessage::MainEntry {
				action,
				handle,
				in_args,
				out_args,
			},
		)
	})
}

pub fn init_registry<F>(init_function: F)
where
	F: FnOnce(&mut Registry),
{
	GLOBAL_REGISTRY.get_or_init(|| {
			let mut registry = Registry::new();
			init_function(&mut registry);
			for plugin in &registry.plugins {
				info!("Registered plugin {}", plugin);
			}
			registry
	});
}

pub fn get_registry() -> &'static Registry {
	GLOBAL_REGISTRY.get().expect("plugin registry is initialized by the exports")
}

pub fn ofx_get_number_of_plugins<F>(init_function: F) -> Int
where
	F: FnOnce(&mut Registry),
{
	match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		init_registry(init_function);
		get_registry().count()
	})) {
		Ok(count) => count,
		Err(payload) => {
			error!(
				"Panic in OfxGetNumberOfPlugins: {}",
				format_panic_payload(payload.as_ref())
			);
			0
		}
	}
}

pub fn ofx_get_plugin<F>(init_function: F, nth: Int) -> *const OfxPlugin
where
	F: FnOnce(&mut Registry),
{
	match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		init_registry(init_function);
		get_registry()
			.try_ofx_plugin(nth)
			.map_or(std::ptr::null(), |plugin| plugin as *const OfxPlugin)
	})) {
		Ok(ptr) => ptr,
		Err(payload) => {
			error!(
				"Panic in OfxGetPlugin({}): {}",
				nth,
				format_panic_payload(payload.as_ref())
			);
			std::ptr::null()
		}
	}
}

#[macro_export]
macro_rules! plugin_module {
	($name:expr, $api_version:expr, $plugin_version:expr, $factory:expr) => {
		pub fn name() -> &'static str {
			$name
		}

		pub fn module_name() -> &'static str {
			module_path!() //.split("::").last().as_ref().unwrap()
		}

		pub fn new_instance() -> Box<Execute> {
			Box::new($factory())
		}

		pub fn api_version() -> ApiVersion {
			$api_version
		}

		pub fn plugin_version() -> PluginVersion {
			$plugin_version
		}

		pub extern "C" fn set_host(host: *mut ofx::OfxHost) {
			unsafe { ofx::set_host_for_plugin(module_name(), host) }
		}

		pub extern "C" fn main_entry(
			action: ofx::CharPtr,
			handle: ofx::VoidPtr,
			in_args: ofx::OfxPropertySetHandle,
			out_args: ofx::OfxPropertySetHandle,
		) -> super::Int {
			ofx::main_entry_for_plugin(module_name(), action, handle, in_args, out_args)
		}
	};
}

#[macro_export]
macro_rules! register_plugin {
	($registry:ident, $module:ident) => {
		$registry.add(
			$module::module_name(),
			$module::name(),
			$module::api_version(),
			$module::plugin_version(),
			$module::new_instance(),
			$module::set_host,
			$module::main_entry,
			);
	};
}

#[macro_export]
macro_rules! build_plugin_registry {
	($init_callback:ident) => {
		#[no_mangle]
		pub extern "C" fn OfxGetNumberOfPlugins() -> Int {
			$crate::ofx_get_number_of_plugins($init_callback)
		}

		#[no_mangle]
		pub extern "C" fn OfxGetPlugin(nth: Int) -> *const OfxPlugin {
			$crate::ofx_get_plugin($init_callback, nth)
		}

		pub fn show_plugins() -> Vec<String> {
			unsafe {
				let n = OfxGetNumberOfPlugins();
				for i in 0..n {
					OfxGetPlugin(i);
				}
				(0..n)
					.map(|i| {
						let plugin = get_registry().get_plugin(i as usize);
						format!("{}", plugin)
					})
					.collect()
			}
		}
	};
}
