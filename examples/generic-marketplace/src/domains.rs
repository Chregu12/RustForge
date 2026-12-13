use crate::{ListingType, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyTransaction { Sale, Rent }
#[derive(Debug, Serialize, Deserialize)]
pub struct Property {
    pub transaction: PropertyTransaction,
    pub living_area_m2: u32,
    pub rooms_half_units: u16,
    pub postal_code: String,
    pub city: String,
}
impl ListingType for Property {
    const KIND: &'static str = "real_estate";
    fn validate(&self) -> Result<()> {
        if self.living_area_m2 == 0 || self.rooms_half_units == 0 ||
           self.postal_code.trim().is_empty() || self.city.trim().is_empty() {
            return Err("invalid property attributes".into());
        }
        Ok(())
    }
    fn search_mapping() -> Value {
        json!({"transaction":{"type":"keyword"},"living_area_m2":{"type":"integer"},
            "rooms_half_units":{"type":"integer"},"postal_code":{"type":"keyword"},"city":{"type":"keyword"}})
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Vehicle {
    pub make: String,
    pub model: String,
    pub first_registration_year: u16,
    pub mileage_km: u32,
    pub fuel_type: String,
}
impl ListingType for Vehicle {
    const KIND: &'static str = "vehicle";
    fn validate(&self) -> Result<()> {
        if self.make.trim().is_empty() || self.model.trim().is_empty() ||
           self.fuel_type.trim().is_empty() || self.first_registration_year < 1886 {
            return Err("invalid vehicle attributes".into());
        }
        Ok(())
    }
    fn search_mapping() -> Value {
        json!({"make":{"type":"keyword"},"model":{"type":"keyword"},
            "first_registration_year":{"type":"integer"},"mileage_km":{"type":"long"},
            "fuel_type":{"type":"keyword"}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Listing;
    use uuid::Uuid;
    fn listing<T>(attributes: T) -> Listing<T> {
        Listing { id: Uuid::new_v4(), tenant_id: Uuid::new_v4(), seller_id: Uuid::new_v4(),
            title: "Test".into(), price_minor: Some(100_00), currency: "CHF".into(), revision: 1, attributes }
    }
    #[test]
    fn domains_share_core() {
        let p = listing(Property { transaction: PropertyTransaction::Rent, living_area_m2: 90,
            rooms_half_units: 7, postal_code: "8000".into(), city: "Zurich".into() });
        let v = listing(Vehicle { make: "Mini".into(), model: "Countryman".into(),
            first_registration_year: 2024, mileage_km: 2000, fuel_type: "petrol".into() });
        assert_eq!(p.project().unwrap().kind, "real_estate");
        assert_eq!(v.project().unwrap().kind, "vehicle");
        assert_eq!(p.project().unwrap().document["attributes"]["rooms_half_units"], 7);
    }
    #[test]
    fn invalid_property_rejected() {
        let p = listing(Property { transaction: PropertyTransaction::Sale, living_area_m2: 0,
            rooms_half_units: 7, postal_code: "8000".into(), city: "Zurich".into() });
        assert!(p.project().is_err());
    }
}
